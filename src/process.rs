use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::SyncSender;
use std::thread;
use std::time::Duration;

use crate::config::{exe_dir, CommandConfig};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const MAX_LEFTOVER_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 4_096;

#[derive(Clone, Debug)]
pub enum Event {
    Log {
        index: usize,
        generation: u64,
        line: String,
    },
    Status {
        index: usize,
        generation: u64,
        status: String,
    },
    Pid {
        index: usize,
        generation: u64,
        pid: u32,
    },
    Footer(String),
    Idle,
    ExitReady,
}

pub fn hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    cmd.stdin(Stdio::null());
    cmd
}

pub fn run_hidden_wait(command_line: &str, workdir: &Path) -> (i32, String) {
    let mut cmd = hidden_command("cmd.exe");
    cmd.args(["/d", "/s", "/c"])
        .raw_arg(command_line)
        .current_dir(workdir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = cmd.output();
    match output {
        Ok(out) => {
            let mut text = decode_output(&out.stdout);
            let err = decode_output(&out.stderr);
            if !err.trim().is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&err);
            }
            (out.status.code().unwrap_or(1), text)
        }
        Err(err) => (1, format!("[错误] 无法执行命令: {err}")),
    }
}

pub fn spawn_logged(
    index: usize,
    generation: u64,
    command_line: &str,
    workdir: &Path,
    tx: SyncSender<Event>,
) -> Result<u32, String> {
    let mut spawn_cmd = hidden_command("cmd.exe");
    spawn_cmd
        .args(["/d", "/s", "/c"])
        .raw_arg(command_line)
        .current_dir(workdir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_cmd
        .spawn()
        .map_err(|e| format!("[错误] 无法启动: {e}"))?;
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let tx_out = tx.clone();
    if let Some(stdout) = stdout {
        thread::spawn(move || pump_stream(index, generation, stdout, tx_out));
    }
    if let Some(stderr) = stderr {
        let tx_err = tx.clone();
        thread::spawn(move || pump_stream(index, generation, stderr, tx_err));
    }
    thread::spawn(move || {
        let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
        let _ = tx.send(Event::Log {
            index,
            generation,
            line: format!("[进程已退出] 返回码 {code}"),
        });
        let status = if code == 0 { "已停止" } else { "已退出" };
        let _ = tx.send(Event::Status {
            index,
            generation,
            status: status.into(),
        });
    });
    Ok(pid)
}

fn pump_stream(index: usize, generation: u64, mut stream: impl Read, tx: SyncSender<Event>) {
    let mut buf = [0u8; 4096];
    let mut leftover = Vec::new();
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                leftover.extend_from_slice(&buf[..n]);
                emit_lines(index, generation, &mut leftover, &tx, false);
                if leftover.len() > MAX_LEFTOVER_BYTES {
                    emit_raw_line(index, generation, &leftover, &tx);
                    leftover.clear();
                }
            }
            Err(_) => break,
        }
    }
    emit_lines(index, generation, &mut leftover, &tx, true);
}

fn emit_raw_line(index: usize, generation: u64, data: &[u8], tx: &SyncSender<Event>) {
    let mut text = decode_output(data);
    if text.len() > MAX_LINE_BYTES {
        let mut end = MAX_LINE_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(" …");
    }
    if !text.is_empty() {
        let _ = tx.send(Event::Log {
            index,
            generation,
            line: text,
        });
    }
}

fn emit_lines(
    index: usize,
    generation: u64,
    leftover: &mut Vec<u8>,
    tx: &SyncSender<Event>,
    flush: bool,
) {
    loop {
        let n_pos = leftover.iter().position(|&b| b == b'\n');
        let r_pos = leftover.iter().position(|&b| b == b'\r');
        let cut = match (n_pos, r_pos) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let Some(idx) = cut else {
            break;
        };
        let line = leftover.drain(..idx).collect::<Vec<_>>();
        if leftover.first() == Some(&b'\r') {
            leftover.remove(0);
        }
        if leftover.first() == Some(&b'\n') {
            leftover.remove(0);
        }
        emit_raw_line(index, generation, &line, tx);
    }
    if flush && !leftover.is_empty() {
        emit_raw_line(index, generation, leftover, tx);
        leftover.clear();
    }
}

pub fn resolve_workdir(workdir: &str) -> PathBuf {
    let trimmed = workdir.trim();
    if trimmed.is_empty() {
        exe_dir()
    } else {
        PathBuf::from(trimmed)
    }
}

pub fn kill_pid_tree(pid: u32) {
    let _ = hidden_command("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub fn start_one(
    index: usize,
    generation: u64,
    total: usize,
    cfg: &CommandConfig,
    tx: &SyncSender<Event>,
) -> Result<u32, String> {
    let _ = tx.send(Event::Status {
        index,
        generation,
        status: "启动中".into(),
    });
    let _ = tx.send(Event::Log {
        index,
        generation,
        line: format!("[{}/{}] 正在启动 {}…", index + 1, total, cfg.name),
    });
    let workdir = resolve_workdir(&cfg.workdir);
    if !cfg.before.trim().is_empty() {
        let _ = tx.send(Event::Log {
            index,
            generation,
            line: format!("$ {}", cfg.before),
        });
        let (code, output) = run_hidden_wait(&cfg.before, &workdir);
        for line in output.lines() {
            if !line.trim().is_empty() {
                let _ = tx.send(Event::Log {
                    index,
                    generation,
                    line: line.to_string(),
                });
            }
        }
        if code != 0 {
            let _ = tx.send(Event::Status {
                index,
                generation,
                status: "失败".into(),
            });
            return Err(format!("{} 的启动前命令失败，返回码 {code}", cfg.name));
        }
    }
    if cfg.command.trim().is_empty() {
        let _ = tx.send(Event::Status {
            index,
            generation,
            status: "失败".into(),
        });
        return Err(format!("{} 没有配置启动命令", cfg.name));
    }
    let _ = tx.send(Event::Log {
        index,
        generation,
        line: format!("$ {}", cfg.command),
    });
    match spawn_logged(index, generation, &cfg.command, &workdir, tx.clone()) {
        Ok(pid) => {
            let _ = tx.send(Event::Pid {
                index,
                generation,
                pid,
            });
            let _ = tx.send(Event::Status {
                index,
                generation,
                status: "运行中".into(),
            });
            Ok(pid)
        }
        Err(err) => {
            let _ = tx.send(Event::Log {
                index,
                generation,
                line: err.clone(),
            });
            let _ = tx.send(Event::Status {
                index,
                generation,
                status: "失败".into(),
            });
            Err(err)
        }
    }
}

pub fn stop_one(
    index: usize,
    generation: u64,
    pid: Option<u32>,
    cfg: &CommandConfig,
    tx: &SyncSender<Event>,
) {
    let _ = tx.send(Event::Log {
        index,
        generation,
        line: "正在停止…".into(),
    });
    if let Some(pid) = pid {
        kill_pid_tree(pid);
    }
    if !cfg.stop_command.trim().is_empty() {
        let workdir = resolve_workdir(&cfg.workdir);
        let (_, output) = run_hidden_wait(&cfg.stop_command, &workdir);
        for line in output.lines() {
            if !line.trim().is_empty() {
                let _ = tx.send(Event::Log {
                    index,
                    generation,
                    line: line.to_string(),
                });
            }
        }
    }
    let _ = tx.send(Event::Status {
        index,
        generation,
        status: "已停止".into(),
    });
}

pub fn sleep_interruptible(ms: u64, aborted: &dyn Fn() -> bool) -> bool {
    let steps = (ms / 100).max(1);
    for _ in 0..steps {
        if aborted() {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
    !aborted()
}

pub fn decode_output(data: &[u8]) -> String {
    if data.is_empty() {
        return String::new();
    }
    if data.starts_with(&[0xFF, 0xFE]) || data.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(data);
    }
    if data.len() >= 4 && data[1] == 0 && data[3] == 0 {
        return decode_utf16_le(data);
    }
    if let Ok(text) = std::str::from_utf8(data) {
        return text.to_string();
    }
    decode_code_page(data, 936).unwrap_or_else(|| String::from_utf8_lossy(data).into_owned())
}

fn decode_utf16(data: &[u8]) -> String {
    if data.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = data[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        decode_utf16_le(data.strip_prefix(&[0xFF, 0xFE]).unwrap_or(data))
    }
}

fn decode_utf16_le(data: &[u8]) -> String {
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn decode_code_page(data: &[u8], code_page: u32) -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            multi: *const u8,
            cb_multi: i32,
            wide: *mut u16,
            cch_wide: i32,
        ) -> i32;
    }
    unsafe {
        let needed = MultiByteToWideChar(
            code_page,
            0,
            data.as_ptr(),
            data.len() as i32,
            std::ptr::null_mut(),
            0,
        );
        if needed <= 0 {
            return None;
        }
        let mut wide = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(
            code_page,
            0,
            data.as_ptr(),
            data.len() as i32,
            wide.as_mut_ptr(),
            needed,
        );
        if written <= 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&wide[..written as usize]))
    }
}
