//! Stop a process without leaving children behind.
//!
//! A process that owns a normal window gets `WM_CLOSE`. A console or windowless
//! process gets `CTRL_BREAK`. Stop is finished only after every descendant has
//! exited. Anything still alive is terminated, including later grandchildren in
//! the job object created at spawn.

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::{io::Read, thread, time::Duration};

const GRACE: Duration = Duration::from_secs(25);
const FORCE_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub struct Scope {
    #[cfg(windows)]
    job: isize,
    #[cfg(not(windows))]
    group: bool,
}

impl Scope {
    fn external() -> Self {
        Self {
            #[cfg(windows)]
            job: 0,
            #[cfg(not(windows))]
            group: false,
        }
    }
}

pub struct TrackedProc {
    pid: u32,
    stdout: Option<Box<dyn Read + Send>>,
    stderr: Option<Box<dyn Read + Send>>,
    #[cfg(windows)]
    process: std::os::windows::io::OwnedHandle,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
    #[cfg(not(windows))]
    child: std::sync::Mutex<std::process::Child>,
    #[cfg(not(windows))]
    group: bool,
}

impl TrackedProc {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn take_stdout(&mut self) -> Option<Box<dyn Read + Send>> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<Box<dyn Read + Send>> {
        self.stderr.take()
    }

    pub fn try_wait(&self) -> Result<Option<i32>, String> {
        #[cfg(windows)]
        {
            win::try_wait(&self.process)
        }
        #[cfg(not(windows))]
        {
            match self
                .child
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .try_wait()
            {
                Ok(Some(status)) => Ok(Some(status.code().unwrap_or(-1))),
                Ok(None) => Ok(None),
                Err(err) => Err(err.to_string()),
            }
        }
    }

    pub(crate) fn scope(&self) -> Scope {
        #[cfg(windows)]
        {
            Scope {
                job: self
                    .job
                    .as_ref()
                    .map(|handle| handle.as_raw_handle() as isize)
                    .unwrap_or(0),
            }
        }
        #[cfg(not(windows))]
        {
            Scope { group: self.group }
        }
    }
}

pub fn external_scope() -> Scope {
    Scope::external()
}

pub fn stop_pid(pid: u32, graceful: bool) -> Result<String, String> {
    stop_with(pid, Scope::external(), graceful, &|_| {})
}

pub fn stop_with(
    pid: u32,
    scope: Scope,
    graceful: bool,
    notify: &dyn Fn(&str),
) -> Result<String, String> {
    if pid == 0 || pid == std::process::id() {
        return Err("不能结束该进程".into());
    }
    #[cfg(windows)]
    {
        win::stop(pid, scope, graceful, notify)
    }
    #[cfg(not(windows))]
    {
        unix::stop(pid, scope, graceful, notify)
    }
}

pub fn spawn(command: &str, cwd: &str) -> Result<TrackedProc, String> {
    #[cfg(windows)]
    {
        win::spawn(command, cwd)
    }
    #[cfg(not(windows))]
    {
        unix::spawn(command, cwd)
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::ffi::OsStr;
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::sync::Mutex;
    use std::time::Instant;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT, HWND, LPARAM,
        WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
    };
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::System::Console::{
        AttachConsole, FreeConsole, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
        CTRL_BREAK_EVENT,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject,
    };
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CreateProcessW, GetExitCodeProcess, OpenProcess, ResumeThread, TerminateProcess,
        WaitForSingleObject, CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
        CREATE_SUSPENDED, PROCESS_INFORMATION, PROCESS_TERMINATE, STARTF_USESHOWWINDOW,
        STARTF_USESTDHANDLES, STARTUPINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };

    static CONSOLE_LOCK: Mutex<()> = Mutex::new(());

    pub fn try_wait(process: &OwnedHandle) -> Result<Option<i32>, String> {
        let handle = HANDLE(process.as_raw_handle());
        let status = unsafe { WaitForSingleObject(handle, 0) };
        if status == WAIT_TIMEOUT {
            return Ok(None);
        }
        if status != WAIT_OBJECT_0 {
            return Err(format!("等待进程失败：{status:?}"));
        }
        let mut code = 0u32;
        unsafe { GetExitCodeProcess(handle, &mut code) }.map_err(|err| err.to_string())?;
        Ok(Some(code as i32))
    }

    pub fn spawn(command: &str, cwd: &str) -> Result<TrackedProc, String> {
        let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".into());
        let mut cmdline = wide(&format!("\"{comspec}\" /D /S /C \"{command}\""));
        let cwd_wide = (!cwd.trim().is_empty()).then(|| wide(cwd.trim()));
        let (stdin_read, stdin_write) = pipe_pair()?;
        let (stdout_read, stdout_write) = pipe_pair()?;
        let (stderr_read, stderr_write) = pipe_pair()?;
        clear_inherit(&stdin_write)?;
        clear_inherit(&stdout_read)?;
        clear_inherit(&stderr_read)?;
        drop(stdin_write);

        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW,
            wShowWindow: 0,
            hStdInput: HANDLE(stdin_read.as_raw_handle()),
            hStdOutput: HANDLE(stdout_write.as_raw_handle()),
            hStdError: HANDLE(stderr_write.as_raw_handle()),
            ..STARTUPINFOW::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        let cwd_ptr = cwd_wide
            .as_ref()
            .map(|value| PCWSTR(value.as_ptr()))
            .unwrap_or_else(PCWSTR::null);
        unsafe {
            CreateProcessW(
                PCWSTR::null(),
                Some(PWSTR(cmdline.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_NEW_CONSOLE | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED,
                None,
                cwd_ptr,
                &startup,
                &mut info,
            )
        }
        .map_err(|err| format!("启动失败：{err}"))?;

        drop(stdin_read);
        drop(stdout_write);
        drop(stderr_write);
        let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess.0) };
        let thread = unsafe { OwnedHandle::from_raw_handle(info.hThread.0) };
        let job = assign_job(&process);
        if unsafe { ResumeThread(HANDLE(thread.as_raw_handle())) } == u32::MAX {
            unsafe {
                let _ = TerminateProcess(HANDLE(process.as_raw_handle()), 1);
            }
            return Err("恢复进程失败".into());
        }
        drop(thread);

        Ok(TrackedProc {
            pid: info.dwProcessId,
            stdout: Some(Box::new(unsafe {
                File::from_raw_handle(stdout_read.into_raw_handle())
            })),
            stderr: Some(Box::new(unsafe {
                File::from_raw_handle(stderr_read.into_raw_handle())
            })),
            process,
            job,
        })
    }

    pub fn stop(
        pid: u32,
        scope: Scope,
        graceful: bool,
        notify: &dyn Fn(&str),
    ) -> Result<String, String> {
        if living_tree(pid)?.is_empty() {
            return Ok("进程已退出".into());
        }
        if graceful {
            let tree = living_tree(pid)?;
            let (gui, console_window, ctrl) = notify_tree(pid, &tree);
            if gui > 0 || console_window || ctrl {
                notify(&waiting_text(gui, console_window, ctrl));
                if wait_clear(pid, GRACE)? {
                    return Ok("进程树已退出".into());
                }
                notify("关闭通知超时，正在结束进程树");
            } else {
                notify("进程没有可通知的窗口或控制台，正在结束进程树");
            }
        } else {
            notify("正在结束进程树");
        }
        force_until_clear(pid, scope)
    }

    fn waiting_text(gui: usize, console_window: bool, ctrl: bool) -> String {
        match (gui > 0 || console_window, ctrl) {
            (true, true) => "已发送窗口关闭消息和控制台关闭信号，等待进程退出".into(),
            (true, false) => "已发送窗口关闭消息，等待进程退出".into(),
            (false, true) => "已发送控制台关闭信号，等待进程退出".into(),
            (false, false) => "正在结束进程树".into(),
        }
    }

    fn force_until_clear(pid: u32, scope: Scope) -> Result<String, String> {
        let deadline = Instant::now() + FORCE_WAIT;
        let mut sent = false;
        loop {
            release_idle_shell(pid)?;
            let left = living_tree(pid)?;
            if left.is_empty() {
                return Ok("进程树已退出".into());
            }
            if !sent {
                if scope.job != 0 {
                    unsafe {
                        let _ = TerminateJobObject(HANDLE(scope.job as *mut _), 1);
                    }
                }
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .creation_flags(CREATE_NO_WINDOW.0)
                    .output();
                sent = true;
            }
            for child in left {
                terminate(child);
            }
            if Instant::now() >= deadline {
                let left = living_tree(pid)?;
                if left.is_empty() {
                    return Ok("进程树已退出".into());
                }
                let ids = left
                    .iter()
                    .map(|item| item.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!("进程仍在运行：{ids}"));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn notify_tree(root: u32, tree: &[u32]) -> (usize, bool, bool) {
        let mut gui_owners = HashSet::new();
        let mut gui = 0usize;
        for (owner, hwnd, console) in top_windows(tree) {
            if console || is_console_host(owner).unwrap_or(false) {
                continue;
            }
            gui_owners.insert(owner);
            if unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok() } {
                gui += 1;
            }
        }
        let console_window = close_console_windows(tree);
        let mut ctrl = false;
        if !console_window && !gui_owners.contains(&root) {
            ctrl = signal_break(root).is_ok();
        }
        if !console_window && !ctrl {
            for pid in tree {
                if *pid != root && !gui_owners.contains(pid) && signal_break(*pid).is_ok() {
                    ctrl = true;
                }
            }
        }
        (gui, console_window, ctrl)
    }

    fn close_console_windows(tree: &[u32]) -> bool {
        let mut closed = false;
        for (_owner, hwnd, _) in top_windows(tree) {
            if class_name(hwnd) != "ConsoleWindowClass" {
                continue;
            }
            if unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok() } {
                closed = true;
            }
        }
        closed
    }

    unsafe extern "system" fn swallow_ctrl(_event: u32) -> windows::core::BOOL {
        true.into()
    }

    fn signal_break(pid: u32) -> Result<(), String> {
        let _guard = CONSOLE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        unsafe {
            let _ = FreeConsole();
            AttachConsole(pid).map_err(|err| err.to_string())?;
            // Group 0 reaches every process on this console. A pid-sized group id
            // often returns success without delivering the event.
            let _ = SetConsoleCtrlHandler(Some(swallow_ctrl), true);
            let sent = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0);
            thread::sleep(Duration::from_millis(200));
            let _ = FreeConsole();
            let _ = SetConsoleCtrlHandler(Some(swallow_ctrl), false);
            sent.map_err(|err| err.to_string())
        }
    }

    fn is_console_host(pid: u32) -> Result<bool, String> {
        let Some(name) = image_name(pid)? else {
            return Ok(false);
        };
        Ok(name.eq_ignore_ascii_case("conhost.exe"))
    }

    fn top_windows(pids: &[u32]) -> Vec<(u32, HWND, bool)> {
        let wanted: HashSet<u32> = pids.iter().copied().collect();
        let mut hwnds = Vec::new();
        unsafe {
            let _ = EnumWindows(
                Some(collect_windows),
                LPARAM(&mut hwnds as *mut Vec<HWND> as isize),
            );
        }
        hwnds
            .into_iter()
            .filter_map(|hwnd| {
                let mut owner = 0u32;
                unsafe {
                    GetWindowThreadProcessId(hwnd, Some(&mut owner));
                }
                if !wanted.contains(&owner) {
                    return None;
                }
                let class = class_name(hwnd);
                let console = class == "ConsoleWindowClass" || class == "IME";
                Some((owner, hwnd, console))
            })
            .collect()
    }

    unsafe extern "system" fn collect_windows(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let list = &mut *(lparam.0 as *mut Vec<HWND>);
        list.push(hwnd);
        true.into()
    }

    fn class_name(hwnd: HWND) -> String {
        let mut buf = [0u16; 64];
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..len as usize])
        }
    }

    fn terminate(pid: u32) {
        if pid == 0 || pid == std::process::id() {
            return;
        }
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_TERMINATE, false, pid) else {
                return;
            };
            let _ = TerminateProcess(handle, 1);
            let _ = CloseHandle(handle);
        }
    }

    fn wait_clear(pid: u32, timeout: Duration) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        loop {
            release_idle_shell(pid)?;
            if living_tree(pid)?.is_empty() {
                return Ok(true);
            }
            if timeout.is_zero() || Instant::now() >= deadline {
                return Ok(false);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// `cmd /C` can sit on "Terminate batch job (Y/N)?" after the real process
    /// has already exited. End that shell once it has no descendants left.
    fn release_idle_shell(root: u32) -> Result<(), String> {
        let tree = living_tree(root)?;
        if tree.len() == 1 && tree[0] == root && is_shell(root)? {
            terminate(root);
        }
        Ok(())
    }

    fn is_shell(pid: u32) -> Result<bool, String> {
        let Some(name) = image_name(pid)? else {
            return Ok(false);
        };
        let name = name.to_ascii_lowercase();
        Ok(name == "cmd.exe" || name == "powershell.exe" || name == "pwsh.exe")
    }

    fn image_name(pid: u32) -> Result<Option<String>, String> {
        Ok(relations()?
            .into_iter()
            .find(|(id, _, _)| *id == pid)
            .map(|(_, _, name)| name))
    }

    fn living_tree(root: u32) -> Result<Vec<u32>, String> {
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut alive = HashSet::new();
        for (pid, ppid, _) in relations()? {
            if pid == 0 {
                continue;
            }
            alive.insert(pid);
            children.entry(ppid).or_default().push(pid);
        }
        let mut found = Vec::new();
        let mut seen = HashSet::from([root]);
        let mut stack = vec![root];
        while let Some(pid) = stack.pop() {
            if alive.contains(&pid) {
                found.push(pid);
            }
            if let Some(kids) = children.get(&pid) {
                for kid in kids {
                    if seen.insert(*kid) {
                        stack.push(*kid);
                    }
                }
            }
        }
        Ok(found)
    }

    fn relations() -> Result<Vec<(u32, u32, String)>, String> {
        unsafe {
            let snap =
                CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).map_err(|err| err.to_string())?;
            let mut out = Vec::new();
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..PROCESSENTRY32W::default()
            };
            if Process32FirstW(snap, &mut entry).is_ok() {
                loop {
                    out.push((
                        entry.th32ProcessID,
                        entry.th32ParentProcessID,
                        exe_file(&entry),
                    ));
                    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
                    if Process32NextW(snap, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
            Ok(out)
        }
    }

    fn exe_file(entry: &PROCESSENTRY32W) -> String {
        let len = entry
            .szExeFile
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(entry.szExeFile.len());
        String::from_utf16_lossy(&entry.szExeFile[..len])
    }

    fn assign_job(process: &OwnedHandle) -> Option<OwnedHandle> {
        let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.ok()?;
        let job = unsafe { OwnedHandle::from_raw_handle(job.0) };
        unsafe {
            AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(process.as_raw_handle()))
        }
        .ok()?;
        Some(job)
    }

    fn pipe_pair() -> Result<(OwnedHandle, OwnedHandle), String> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        let mut read = HANDLE(std::ptr::null_mut());
        let mut write = HANDLE(std::ptr::null_mut());
        unsafe { CreatePipe(&mut read, &mut write, Some(&attributes), 0) }
            .map_err(|err| err.to_string())?;
        Ok((unsafe { OwnedHandle::from_raw_handle(read.0) }, unsafe {
            OwnedHandle::from_raw_handle(write.0)
        }))
    }

    fn clear_inherit(handle: &OwnedHandle) -> Result<(), String> {
        unsafe {
            SetHandleInformation(
                HANDLE(handle.as_raw_handle()),
                HANDLE_FLAG_INHERIT.0,
                HANDLE_FLAGS(0),
            )
            .map_err(|err| err.to_string())
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
}

#[cfg(not(windows))]
mod unix {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    pub fn spawn(command: &str, cwd: &str) -> Result<TrackedProc, String> {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]).process_group(0);
        if !cwd.trim().is_empty() {
            cmd.current_dir(cwd.trim());
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|err| err.to_string())?;
        let pid = child.id();
        let stdout = child
            .stdout
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>);
        let stderr = child
            .stderr
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>);
        Ok(TrackedProc {
            pid,
            stdout,
            stderr,
            child: std::sync::Mutex::new(child),
            group: true,
        })
    }

    pub fn stop(
        pid: u32,
        scope: Scope,
        graceful: bool,
        notify: &dyn Fn(&str),
    ) -> Result<String, String> {
        if !alive(pid, scope.group) {
            return Ok("进程已退出".into());
        }
        if graceful {
            notify("已发送 SIGTERM，等待进程退出");
            let _ = signal(pid, scope.group, "-TERM");
            if wait_clear(pid, scope.group, GRACE) {
                return Ok("进程树已退出".into());
            }
            notify("关闭通知超时，正在结束进程树");
        } else {
            notify("正在结束进程树");
        }
        let _ = signal(pid, scope.group, "-KILL");
        if wait_clear(pid, scope.group, FORCE_WAIT) {
            Ok("进程树已退出".into())
        } else {
            Err(format!("进程仍在运行：{pid}"))
        }
    }

    fn wait_clear(pid: u32, group: bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !alive(pid, group) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn alive(pid: u32, group: bool) -> bool {
        let target = if group {
            format!("-{pid}")
        } else {
            pid.to_string()
        };
        Command::new("kill")
            .args(["-0", &target])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn signal(pid: u32, group: bool, sig: &str) -> Result<(), String> {
        let target = if group {
            format!("-{pid}")
        } else {
            pid.to_string()
        };
        let out = Command::new("kill")
            .args([sig, &target])
            .output()
            .map_err(|err| err.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn missing_pid_is_already_stopped() {
        let message = stop_pid(0xFFFF_FFFC, true).expect("missing pid");
        assert_eq!(message, "进程已退出");
    }

    #[test]
    fn spawn_captures_output_and_stop_clears_the_tree() {
        let mut proc_ = spawn("echo closedport-spawn-ok", "").expect("spawn");
        let mut output = String::new();
        proc_
            .take_stdout()
            .unwrap()
            .read_to_string(&mut output)
            .expect("stdout");
        assert!(output.contains("closedport-spawn-ok"), "{output}");

        let running = spawn("ping -n 30 127.0.0.1", "").expect("spawn ping");
        thread::sleep(Duration::from_millis(500));
        let pid = running.pid();
        let scope = running.scope();
        let note = stop_with(pid, scope, true, &|_| {}).expect("stop");
        let again = stop_pid(pid, true).expect("second stop");
        assert_eq!(again, "进程已退出", "{note} / {again}");
    }
}
