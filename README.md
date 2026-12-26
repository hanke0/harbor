# Harbor

Harbor 是一个 Windows 启动器。它在同一个窗口里运行多条本地命令，不弹出 CMD 窗口，并把输出显示在程序界面中。

窗口标题和配置文件名跟随 exe 文件名。把 `Harbor.exe` 改名为 `QuietDock.exe` 后，标题会变成 QuietDock，并读取同目录下的 `QuietDock.ini`。

## 功能

- 用同目录 INI 配置多条启动命令，也可以在界面里编辑
- 命令通过隐藏的 `cmd.exe` 执行，日志显示在窗口内
- 日志窗口支持搜索、拖动选择复制，以及一键复制全部日志
- 支持全部启动、全部停止、全部重新启动
- 右键命令名称或状态块，可以单独启动、停止、重启
- 同一个 exe 只允许运行一个窗口；命令已在运行时，再次启动不会拉起第二套进程
- 关闭窗口时会先停止已启动的命令，等停止完成后再退出
- 点击“防止休眠”后，系统空闲时也不会睡眠；再点一次或关闭程序后恢复
- 支持高 DPI
- 每条命令的日志最多保留 2000 行或约 1MB，单行最长 4KB

## 使用

1. 把 `Harbor.exe` 放到任意目录。
2. 首次运行时，程序会在同目录生成 `Harbor.ini`。
3. 在配置页添加命令，或直接编辑 INI 后重新打开程序。
4. 点击“启动全部”，或右键单条命令进行启动、停止、重启。
5. 需要电脑一直运行时，点击“防止休眠”。

工作目录留空时，使用 exe 所在目录。

## 配置示例

```ini
[launcher]
auto_start=true

[command.1]
name=Example
enabled=true
workdir=
before=
command=ping -t 127.0.0.1
stop_command=
delay_ms=0
```

| 字段 | 说明 |
| --- | --- |
| `auto_start` | 打开程序后是否自动启动已启用的命令 |
| `name` | 界面上显示的命令名称 |
| `enabled` | 是否参与自动启动和“启动全部” |
| `workdir` | 工作目录，留空则使用 exe 所在目录 |
| `before` | 启动前先执行的命令，失败则不再启动主命令 |
| `command` | 要运行的主命令 |
| `stop_command` | 停止时额外执行的命令 |
| `delay_ms` | 这条命令启动后，再启动下一条之前等待的毫秒数 |

## 构建

需要 Windows、Rust 和 MSVC 工具链。

```powershell
cargo test --locked
cargo build --release --locked
```

生成的程序在 `target/release/Harbor.exe`。

## GitHub Actions

- 推送和 Pull Request 会运行单测，并构建 `Harbor.exe`
- 发布 Release 后，会把 `Harbor.exe` 上传到该 Release 的附件
