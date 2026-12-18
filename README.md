# ClosedPort (Tauri)

这是 `D:\\wwwroot\\electron\\ClosedPort` 的 Tauri 2 + React + Rust 版本，保留端口、进程、目录占用、启动项、hosts、终端、脚本、托盘与悬浮窗功能。

```powershell
npm install
npm run tauri:dev
```

构建安装包：

```powershell
npm run tauri:build
```

发布更新：先提交代码，确认本机 SSH 密钥能免密登录更新服务器
（`ssh -o BatchMode=yes root@111.230.247.111 echo ok`），然后运行：

```powershell
npm run update
```

该命令会把版本号末位 +1，用最近一条提交标题写入 `update.txt`，再同步三处版本号、构建 NSIS 安装包、计算 SHA256、生成更新清单并通过 ssh/scp 上传。打包失败后重跑请加 `-NoBump`。
完整步骤见 `docs/更新流程.md`。

Windows 上部分系统操作（终止系统进程、编辑系统启动项/hosts）需要以管理员身份运行。
