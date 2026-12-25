use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandConfig {
    pub name: String,
    pub enabled: bool,
    pub workdir: String,
    pub before: String,
    pub command: String,
    pub stop_command: String,
    pub delay_ms: u64,
}

impl Default for CommandConfig {
    fn default() -> Self {
        Self {
            name: "新命令".into(),
            enabled: true,
            workdir: String::new(),
            before: String::new(),
            command: String::new(),
            stop_command: String::new(),
            delay_ms: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LauncherConfig {
    pub auto_start: bool,
    pub commands: Vec<CommandConfig>,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            auto_start: true,
            commands: Vec::new(),
        }
    }
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn app_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Harbor".into())
}

pub fn ini_path() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| exe_dir().join(format!("{}.exe", app_name())));
    ini_path_for(&exe)
}

pub fn ini_path_for(exe: &Path) -> PathBuf {
    let stem = exe
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Harbor".into());
    exe.parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{stem}.ini"))
}

pub fn load_or_create() -> io::Result<LauncherConfig> {
    let path = ini_path();
    if !path.exists() {
        let cfg = LauncherConfig::default();
        save(&cfg)?;
        return Ok(cfg);
    }
    load(&path)
}

pub fn load(path: &Path) -> io::Result<LauncherConfig> {
    let raw = fs::read(path)?;
    let text = decode_ini_bytes(&raw);
    Ok(parse_ini(&text))
}

pub fn save(cfg: &LauncherConfig) -> io::Result<()> {
    let path = ini_path();
    let mut out = String::from("\u{feff}");
    out.push_str(&render_ini(cfg));
    fs::write(path, out)
}

fn decode_ini_bytes(raw: &[u8]) -> String {
    let raw = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    String::from_utf8_lossy(raw).into_owned()
}

fn parse_bool(value: &str, default: bool) -> bool {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

fn parse_ini(text: &str) -> LauncherConfig {
    let mut cfg = LauncherConfig {
        auto_start: true,
        commands: Vec::new(),
    };
    let mut current = String::new();
    let mut pending: Option<CommandConfig> = None;

    let flush = |pending: &mut Option<CommandConfig>, commands: &mut Vec<CommandConfig>| {
        if let Some(cmd) = pending.take() {
            commands.push(cmd);
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush(&mut pending, &mut cfg.commands);
            current = line[1..line.len() - 1].trim().to_ascii_lowercase();
            if current.starts_with("command.") {
                pending = Some(CommandConfig::default());
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        if current == "launcher" {
            match key.as_str() {
                "auto_start" => cfg.auto_start = parse_bool(&value, true),
                _ => {}
            }
            continue;
        }
        if let Some(cmd) = pending.as_mut() {
            match key.as_str() {
                "name" => cmd.name = value,
                "enabled" => cmd.enabled = parse_bool(&value, true),
                "workdir" => cmd.workdir = value,
                "before" => cmd.before = value,
                "command" => cmd.command = value,
                "stop_command" => cmd.stop_command = value,
                "delay_ms" => cmd.delay_ms = value.parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    flush(&mut pending, &mut cfg.commands);
    cfg
}

fn render_ini(cfg: &LauncherConfig) -> String {
    let mut out = String::new();
    let name = app_name();
    out.push_str(&format!("; {name} 配置文件，与 {name}.exe 放在同一目录。\n"));
    out.push_str("; 可在程序界面中编辑，也可直接改这个文件后重新打开程序。\n\n");
    out.push_str("[launcher]\n");
    out.push_str(&format!(
        "auto_start={}\n\n",
        if cfg.auto_start { "true" } else { "false" }
    ));
    for (idx, cmd) in cfg.commands.iter().enumerate() {
        out.push_str(&format!("[command.{}]\n", idx + 1));
        out.push_str(&format!("name={}\n", cmd.name));
        out.push_str(&format!(
            "enabled={}\n",
            if cmd.enabled { "true" } else { "false" }
        ));
        out.push_str(&format!("workdir={}\n", cmd.workdir));
        out.push_str(&format!("before={}\n", cmd.before));
        out.push_str(&format!("command={}\n", cmd.command));
        out.push_str(&format!("stop_command={}\n", cmd.stop_command));
        out.push_str(&format!("delay_ms={}\n\n", cmd.delay_ms));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_multiple_commands() {
        let text = r#"
[launcher]
auto_start=false

[command.1]
name=One
command=echo 1
delay_ms=100

[command.2]
name=Two
enabled=false
workdir=D:\tmp
command=echo 2
"#;
        let cfg = parse_ini(text);
        assert!(!cfg.auto_start);
        assert_eq!(cfg.commands.len(), 2);
        assert_eq!(cfg.commands[0].command, "echo 1");
        assert_eq!(cfg.commands[0].delay_ms, 100);
        assert!(!cfg.commands[1].enabled);
        assert_eq!(cfg.commands[1].workdir, r"D:\tmp");
    }

    #[test]
    fn ini_name_follows_exe_name() {
        let path = ini_path_for(Path::new(r"D:\Tools\QuietDock.exe"));
        assert_eq!(path, PathBuf::from(r"D:\Tools\QuietDock.ini"));
    }
}
