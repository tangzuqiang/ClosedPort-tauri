param(
    [switch]$SkipBuild,
    [switch]$SkipPublish,
    [switch]$NoPause,
    [switch]$NoBump,
    [string]$Notes
)

$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

$root = Split-Path -Parent $PSScriptRoot
$updateFile = Join-Path $root "update.txt"
$envFile = Join-Path $PSScriptRoot ".update-server.env"
$utf8 = New-Object System.Text.UTF8Encoding $false

function Write-Utf8File([string]$Path, [string]$Content) {
    [System.IO.File]::WriteAllText($Path, $Content, $utf8)
}

function Read-UpdateFile([string]$Path) {
    if (-not (Test-Path $Path)) {
        throw "找不到 $Path，请按「版本号 更新日志」逐行记录，脚本只读取最后一行"
    }

    $last = $null
    foreach ($line in [System.IO.File]::ReadAllLines($Path, [System.Text.UTF8Encoding]::new($false))) {
        $trim = $line.TrimStart([char]0xFEFF).Trim()
        if ($trim -eq "" -or $trim.StartsWith("#")) {
            continue
        }
        $last = $trim
    }

    if (-not $last) {
        throw "update.txt 没有有效记录，请追加一行：0.1.1 本次更新说明"
    }
    if ($last -notmatch "^(\d+\.\d+\.\d+)\s+(.+)$") {
        throw "最后一行格式不正确：$last`n请写成：版本号 更新日志    例如 0.1.1 修复分支切换"
    }

    return [pscustomobject]@{
        Version = $Matches[1]
        Notes   = $Matches[2].Trim()
    }
}

function Get-ProjectVersion {
    $content = [System.IO.File]::ReadAllText((Join-Path $root "src-tauri\tauri.conf.json"))
    if ($content -notmatch '"version"\s*:\s*"(\d+\.\d+\.\d+)"') {
        throw "tauri.conf.json 中没有 x.y.z 格式的版本号"
    }
    return $Matches[1]
}

function Get-NextVersion([string]$Version) {
    $v = [version]$Version
    return "{0}.{1}.{2}" -f $v.Major, $v.Minor, ($v.Build + 1)
}

function Get-LastCommitSubject {
    $subject = git -C $root log -1 --format=%s
    if ($LASTEXITCODE -ne 0 -or -not "$subject".Trim()) {
        throw "无法读取最近一条 git 提交信息，请用 -Notes 指定更新日志"
    }
    return "$subject".Trim()
}

function Add-UpdateEntry([string]$Path, [string]$Version, [string]$Text) {
    $line = "$Version $Text"
    if (-not (Test-Path $Path)) {
        [System.IO.File]::WriteAllText($Path, $line, (New-Object System.Text.UTF8Encoding $true))
        return
    }
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    $hasBom = $bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF
    $content = [System.IO.File]::ReadAllText($Path, $utf8)
    $newline = if ($content.Contains("`r`n")) { "`r`n" } else { "`n" }
    if ($content.Length -gt 0 -and -not $content.EndsWith("`n")) {
        $content += $newline
    }
    [System.IO.File]::WriteAllText($Path, $content + $line, (New-Object System.Text.UTF8Encoding $hasBom))
}

function Resolve-ReleaseInfo {
    $current = Get-ProjectVersion
    $last = if (Test-Path $updateFile) { Read-UpdateFile $updateFile } else { $null }

    if ($NoBump -or $SkipBuild) {
        if (-not $last) { throw "-NoBump / -SkipBuild 需要 update.txt 中已有记录" }
        Write-Host "沿用 update.txt 最后一行，不自增版本"
        return $last
    }
    if ($last -and ([version]$last.Version -gt [version]$current)) {
        Write-Host "update.txt 最后一行 $($last.Version) 高于当前版本 $current，按手写记录发布"
        return $last
    }

    $next = Get-NextVersion $current
    $source = if ($Notes) { "-Notes 参数" } else { "最近一条 git 提交" }
    $text = if ($Notes) { $Notes.Trim() } else { Get-LastCommitSubject }
    Add-UpdateEntry $updateFile $next $text
    Write-Host "版本 $current -> $next，更新日志取自$source，已追加到 update.txt"
    return [pscustomobject]@{
        Version = $next
        Notes   = $text
    }
}

function Set-FirstMatch([string]$Path, [string]$Pattern, [string]$Replacement, [string]$Version) {
    $content = [System.IO.File]::ReadAllText($Path)
    $updated = [regex]::Replace($content, $Pattern, $Replacement, 1)
    if ($updated -eq $content -and $content -notmatch [regex]::Escape($Version)) {
        throw "未能更新版本号：$Path"
    }
    Write-Utf8File $Path $updated
}

function Sync-ProjectVersion([string]$Version) {
    Set-FirstMatch (Join-Path $root "src-tauri\Cargo.toml") '(?m)^version\s*=\s*"[^"]+"' "version = `"$Version`"" $Version
    Set-FirstMatch (Join-Path $root "src-tauri\tauri.conf.json") '("version"\s*:\s*")[^"]+"' "`${1}$Version`"" $Version
    Set-FirstMatch (Join-Path $root "package.json") '("version"\s*:\s*")[^"]+"' "`${1}$Version`"" $Version
}

function Get-ReleaseDir {
    $dir = Join-Path $root "release"
    if (-not (Test-Path $dir)) {
        New-Item -ItemType Directory -Path $dir | Out-Null
    }
    return $dir
}

function Copy-LocalInstaller([System.IO.FileInfo]$Installer, [string]$Version) {
    $dir = Get-ReleaseDir
    $isSetup = $Installer.Name -match "setup|\.msi$"
    $fileName = if ($isSetup) { $Installer.Name } else { "ClosedPort_${Version}_x64-setup.exe" }
    $dest = Join-Path $dir $fileName
    Copy-Item -Path $Installer.FullName -Destination $dest -Force
    Write-Host "  已保留本地安装包：$dest"
    return Get-Item $dest
}

function Find-Installer([string]$Version) {
    $nsis = Join-Path $root "src-tauri\target\release\bundle\nsis"
    $exact = Join-Path $nsis "ClosedPort_${Version}_x64-setup.exe"
    if (Test-Path $exact) {
        return (Get-Item $exact)
    }
    if (Test-Path $nsis) {
        $found = Get-ChildItem $nsis -Filter "*${Version}*setup.exe" | Sort-Object LastWriteTime -Descending | Select-Object -First 1
        if ($found) {
            return $found
        }
    }
    $plain = Join-Path $root "src-tauri\target\release\closedport.exe"
    if (Test-Path $plain) {
        Write-Host "  未打出 NSIS 安装包，改用 closedport.exe"
        return (Get-Item $plain)
    }
    return $null
}

function Import-UpdateEnv {
    if (Test-Path $envFile) {
        Get-Content $envFile | ForEach-Object {
            if ($_ -match "^\s*#" -or $_ -notmatch "=") { return }
            $pair = $_ -split "=", 2
            Set-Item -Path "Env:$($pair[0].Trim())" -Value $pair[1].Trim()
        }
    }
}

function Invoke-Ssh([string]$Target, [string]$Command) {
    $output = & ssh -o BatchMode=yes -o ConnectTimeout=20 $Target $Command 2>&1
    if ($LASTEXITCODE -ne 0) {
        throw "SSH 命令失败（退出码 $LASTEXITCODE）：$Command`n$($output -join "`n")"
    }
    return ($output -join "`n").Trim()
}

function Send-Scp([string]$Local, [string]$Target, [string]$RemotePath) {
    & scp -o BatchMode=yes -o ConnectTimeout=20 $Local "${Target}:$RemotePath"
    if ($LASTEXITCODE -ne 0) {
        throw "scp 上传失败（退出码 $LASTEXITCODE）：$Local"
    }
}

function Publish-Installer([string]$Installer, [string]$Version, [string]$Notes) {
    Import-UpdateEnv

    $hostName = if ($env:UPDATE_HOST) { $env:UPDATE_HOST } else { "111.230.247.111" }
    $user = if ($env:UPDATE_USER) { $env:UPDATE_USER } else { "root" }
    $remoteDir = if ($env:UPDATE_DIR) { $env:UPDATE_DIR } else { "/usr/share/nginx/html/closedport" }
    $target = "$user@$hostName"

    if (-not (Get-Command ssh -ErrorAction SilentlyContinue) -or -not (Get-Command scp -ErrorAction SilentlyContinue)) {
        throw "找不到 ssh/scp，请先安装 Windows OpenSSH 客户端"
    }
    if (-not (Test-Path $Installer)) {
        throw "找不到安装包：$Installer"
    }

    $exe = Get-Item $Installer
    if ($exe.Length -lt 64) {
        throw "本地安装包过小：$($exe.Length) 字节"
    }
    $hash = (Get-FileHash -Algorithm SHA256 $exe.FullName).Hash.ToLower()
    $isSetup = $exe.Name -match "setup|\.msi$"
    $fileName = if ($isSetup) { $exe.Name } else { "ClosedPort_${Version}_x64-setup.exe" }
    $feedUrl = "http://$hostName/closedport/$fileName"
    $manifestPath = Join-Path $env:TEMP "closedport-latest.json"
    $manifestObj = [ordered]@{
        version    = $Version
        notes      = $Notes
        url        = $feedUrl
        sha256     = $hash
        silentArgs = "/S /R /UPDATE"
    }
    Write-Utf8File $manifestPath ($manifestObj | ConvertTo-Json -Compress)

    Write-Host "通过 SSH 上传 $fileName 和 latest.json 到 ${target}:$remoteDir"
    $whoami = Invoke-Ssh $target "mkdir -p '$remoteDir' && whoami"
    Write-Host "  SSH 已连接（远程用户 $whoami）"

    # 先传到临时文件名，校验通过后再改名，避免客户端下载到半截文件
    $remoteExe = "$remoteDir/$fileName"
    $remoteJson = "$remoteDir/latest.json"
    Write-Host "  上传安装包（$($exe.Length) 字节）…"
    Send-Scp $exe.FullName $target "$remoteExe.uploading"
    Send-Scp $manifestPath $target "$remoteJson.uploading"

    $remoteHash = (Invoke-Ssh $target "sha256sum '$remoteExe.uploading' | cut -d' ' -f1").ToLower()
    if ($remoteHash -ne $hash) {
        Invoke-Ssh $target "rm -f '$remoteExe.uploading' '$remoteJson.uploading'" | Out-Null
        throw "远程安装包校验失败：本地 $hash，远程 $remoteHash"
    }
    Invoke-Ssh $target "chmod 644 '$remoteExe.uploading' '$remoteJson.uploading' && mv -f '$remoteExe.uploading' '$remoteExe' && mv -f '$remoteJson.uploading' '$remoteJson'" | Out-Null
    Write-Host "  已发布，SHA256 校验一致"
    Write-Host "  远程目录：$((Invoke-Ssh $target "ls -1 '$remoteDir'") -replace "`n", ', ')"

    $checkUrl = "http://$hostName/closedport/$fileName"
    try {
        $head = Invoke-WebRequest -Uri $checkUrl -Method Head -UseBasicParsing -TimeoutSec 20
        if ([int]$head.StatusCode -ge 400) {
            throw "HTTP $($head.StatusCode)"
        }
        Write-Host "安装包地址可访问：$checkUrl"
    } catch {
        throw "安装包已上传，但 HTTP 无法下载 $checkUrl ：$($_.Exception.Message)"
    }
    Write-Host "清单地址：http://$hostName/closedport/latest.json"
}
function Wait-ScriptWindow {
    if ($NoPause) { return }
    if (-not [Environment]::UserInteractive) { return }
    try {
        if ([Console]::IsInputRedirected) { return }
    } catch {
        # 控制台不可用时仍尽量停住，避免窗口一闪而过
    }
    Write-Host ""
    Write-Host "执行结束。请查看上方输出，按 Enter 后关闭窗口。"
    try {
        [void][Console]::ReadLine()
    } catch {
        cmd /c pause
    }
}

$script:exitCode = 0
try {
    $info = Resolve-ReleaseInfo
    Write-Host "本次发布：版本 $($info.Version)"
    Write-Host "更新日志："
    Write-Host $info.Notes
    Write-Host ""

    Write-Host "1/3 同步项目版本号"
    Sync-ProjectVersion $info.Version
    Write-Host "  已写入 Cargo.toml / tauri.conf.json / package.json -> $($info.Version)"

    if (-not $SkipBuild) {
        Write-Host ""
        Write-Host "2/3 打包安装包（npm run tauri build）"
        Push-Location $root
        try {
            npm run tauri build
            if ($LASTEXITCODE -ne 0) {
                throw "打包失败，退出码 $LASTEXITCODE"
            }
        } finally {
            Pop-Location
        }
    } else {
        Write-Host ""
        Write-Host "2/3 已跳过打包"
    }

    $installer = Find-Installer $info.Version
    if ($installer) {
        Write-Host "  编译产物：$($installer.FullName)"
        $installer = Copy-LocalInstaller $installer $info.Version
    } elseif ($SkipPublish) {
        Write-Host "  尚未生成安装包，已跳过查找"
    } else {
        throw "未找到版本 $($info.Version) 的安装包，请确认打包成功：src-tauri\target\release\bundle\nsis\"
    }

    if (-not $SkipPublish) {
        Write-Host ""
        Write-Host "3/3 发布到更新服务器"
        Publish-Installer $installer.FullName $info.Version $info.Notes
    } else {
        Write-Host ""
        Write-Host "3/3 已跳过发布"
    }

    Write-Host ""
    Write-Host "完成。本地安装包在 release\ 目录，不会随上传删除。"
    Write-Host "用户将看到版本 $($info.Version) 和 update.txt 中的更新日志。"
} catch {
    $script:exitCode = 1
    Write-Host ""
    Write-Host "失败：$($_.Exception.Message)" -ForegroundColor Red
    if ($_.ScriptStackTrace) {
        Write-Host $_.ScriptStackTrace -ForegroundColor DarkRed
    }
} finally {
    Wait-ScriptWindow
}

exit $script:exitCode
