//! Privileged command launch that keeps authentication secrets out of argv.
//!
//! `sudo -S` reads the password from stdin. The shell script is a separate
//! argument and never contains that secret, including when the password has
//! quotes or other shell metacharacters.

use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use zeroize::Zeroize;

pub(crate) struct CommandInvocation {
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
    pub(crate) stdin_secret: Option<String>,
}

pub(crate) struct SecretRedactor(String);

impl SecretRedactor {
    pub(crate) fn apply(&self, line: &str) -> String {
        if self.0.is_empty() || !line.contains(&self.0) {
            line.to_string()
        } else {
            line.replace(&self.0, "[redacted]")
        }
    }
}

impl Drop for SecretRedactor {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

pub(crate) struct SpawnedCommand {
    pub(crate) child: Child,
    pub(crate) redactor: Option<Arc<SecretRedactor>>,
}

#[derive(Clone)]
struct Tok {
    text: String,
    kind: TokKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Word,
    Op,
}

pub(crate) fn plan_invocation(
    command: &str,
    password: Option<&str>,
) -> Result<CommandInvocation, String> {
    let command = command.trim();
    if command.is_empty() {
        return Err("Empty command".to_string());
    }

    let elevated = command_needs_sudo(command)?;
    let password = password.filter(|value| !value.is_empty());
    if elevated {
        if let Some(secret) = password {
            if secret
                .chars()
                .any(|ch| ch == '\n' || ch == '\r' || ch == '\0')
            {
                return Err(
                    "Password contains a character that cannot be passed to sudo stdin".to_string(),
                );
            }
            let script = strip_sudo_commands(command)?;
            if script.trim().is_empty() {
                return Err("Command is empty after removing sudo".to_string());
            }
            return Ok(CommandInvocation {
                program: "sudo".to_string(),
                args: vec![
                    "-S".to_string(),
                    "-p".to_string(),
                    String::new(),
                    "--".to_string(),
                    shell_program(),
                    shell_flag(),
                    script,
                ],
                stdin_secret: Some(secret.to_string()),
            });
        }
    }

    Ok(CommandInvocation {
        program: shell_program(),
        args: vec![shell_flag(), command.to_string()],
        stdin_secret: None,
    })
}

fn shell_program() -> String {
    #[cfg(windows)]
    {
        "cmd".to_string()
    }
    #[cfg(not(windows))]
    {
        "sh".to_string()
    }
}

fn shell_flag() -> String {
    #[cfg(windows)]
    {
        "/C".to_string()
    }
    #[cfg(not(windows))]
    {
        "-c".to_string()
    }
}

pub(crate) async fn spawn_invocation(
    mut invocation: CommandInvocation,
) -> Result<SpawnedCommand, String> {
    let redactor = invocation
        .stdin_secret
        .as_ref()
        .filter(|secret| !secret.is_empty())
        .map(|secret| Arc::new(SecretRedactor(secret.clone())));

    let mut cmd = Command::new(&invocation.program);
    cmd.args(&invocation.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        cmd.env("TERM", "xterm-256color");
    }
    hide_window(&mut cmd);

    let spawn_result = cmd.spawn();
    let mut child = match spawn_result {
        Ok(child) => child,
        Err(err) => {
            if let Some(mut secret) = invocation.stdin_secret.take() {
                secret.zeroize();
            }
            return Err(scrub(
                format!("Failed to spawn command: {err}"),
                redactor.as_deref(),
            ));
        }
    };

    if let Some(mut secret) = invocation.stdin_secret.take() {
        let write_result = if secret.is_empty() {
            drop(child.stdin.take());
            Ok(())
        } else {
            write_secret(&mut child, &secret).await
        };
        secret.zeroize();
        if let Err(err) = write_result {
            let _ = child.kill().await;
            return Err(scrub(err, redactor.as_deref()));
        }
    } else {
        drop(child.stdin.take());
    }

    Ok(SpawnedCommand { child, redactor })
}

async fn write_secret(child: &mut Child, secret: &str) -> Result<(), String> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Failed to open stdin for authentication".to_string())?;
    let mut bytes = Vec::with_capacity(secret.len() + 1);
    bytes.extend_from_slice(secret.as_bytes());
    bytes.push(b'\n');
    let write = stdin.write_all(&bytes).await;
    bytes.zeroize();
    write.map_err(|err| format!("Failed to send credentials: {err}"))?;
    stdin
        .flush()
        .await
        .map_err(|err| format!("Failed to send credentials: {err}"))?;
    drop(stdin);
    Ok(())
}

fn scrub(message: String, redactor: Option<&SecretRedactor>) -> String {
    match redactor {
        Some(redactor) => redactor.apply(&message),
        None => message,
    }
}

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(windows))]
fn hide_window(_cmd: &mut Command) {}

fn command_needs_sudo(command: &str) -> Result<bool, String> {
    let tokens = tokenize(command)?;
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind == TokKind::Word
            && in_command_position(&tokens[..idx])
            && is_sudo_cmd(&tok.text)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn strip_sudo_commands(command: &str) -> Result<String, String> {
    let tokens = tokenize(command)?;
    let mut kept: Vec<Tok> = Vec::new();
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if tok.kind == TokKind::Word && in_command_position(&kept) && is_sudo_cmd(&tok.text) {
            idx += 1;
            while idx < tokens.len()
                && tokens[idx].kind == TokKind::Word
                && is_flag(&tokens[idx].text)
            {
                let flag = word_value(&tokens[idx].text);
                idx += 1;
                if flag == "--" {
                    break;
                }
                if flag_takes_arg(&flag)
                    && !flag.contains('=')
                    && idx < tokens.len()
                    && tokens[idx].kind == TokKind::Word
                {
                    idx += 1;
                }
            }
            continue;
        }
        kept.push(tokens[idx].clone());
        idx += 1;
    }
    Ok(join_tokens(&kept))
}

fn in_command_position(preceding: &[Tok]) -> bool {
    for prev in preceding.iter().rev() {
        if prev.kind == TokKind::Op {
            return true;
        }
        if prev.kind == TokKind::Word && is_env_assignment(&prev.text) {
            continue;
        }
        return false;
    }
    true
}

fn is_env_assignment(word: &str) -> bool {
    let value = word_value(word);
    let mut chars = value.chars();
    match chars.next() {
        Some(ch) if ch.is_ascii_alphabetic() || ch == '_' => {}
        _ => return false,
    }
    for ch in chars {
        if ch == '=' {
            return true;
        }
        if !(ch.is_ascii_alphanumeric() || ch == '_') {
            return false;
        }
    }
    false
}

fn is_sudo_cmd(word: &str) -> bool {
    let value = word_value(word);
    value == "sudo" || value.ends_with("/sudo")
}

fn is_flag(word: &str) -> bool {
    let value = word_value(word);
    value.starts_with('-') && value != "-"
}

fn flag_takes_arg(flag: &str) -> bool {
    const LONG: &[&str] = &[
        "--user",
        "--group",
        "--prompt",
        "--close-from",
        "--chdir",
        "--other-user",
        "--command-timeout",
        "--auth-type",
        "--role",
        "--type",
        "--host",
    ];
    if LONG.contains(&flag) {
        return true;
    }
    let Some(body) = flag.strip_prefix('-') else {
        return false;
    };
    if body.is_empty() || body.starts_with('-') {
        return false;
    }
    const ARG_SHORT: &[char] = &['u', 'g', 'p', 'C', 'D', 'U', 'T', 'a', 'r', 't', 'h'];
    body.chars()
        .last()
        .is_some_and(|ch| ARG_SHORT.contains(&ch))
}

fn word_value(word: &str) -> String {
    let mut out = String::new();
    let mut chars = word.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                out.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
                continue;
            }
            if ch == '"' {
                in_double = false;
                continue;
            }
            out.push(ch);
            continue;
        }
        match ch {
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            '\'' => in_single = true,
            '"' => in_double = true,
            other => out.push(other),
        }
    }
    out
}

fn tokenize(input: &str) -> Result<Vec<Tok>, String> {
    let bytes = input.as_bytes();
    let mut idx = 0;
    let mut tokens = Vec::new();
    while idx < bytes.len() {
        if bytes[idx] == b'\n' {
            tokens.push(Tok {
                text: "\n".to_string(),
                kind: TokKind::Op,
            });
            idx += 1;
            continue;
        }
        if bytes[idx].is_ascii_whitespace() {
            idx += 1;
            continue;
        }
        if let Some(len) = operator_len(bytes, idx) {
            let text = input[idx..idx + len].to_string();
            tokens.push(Tok {
                text,
                kind: TokKind::Op,
            });
            idx += len;
            continue;
        }
        let start = idx;
        let mut in_single = false;
        let mut in_double = false;
        while idx < bytes.len() {
            let ch = bytes[idx];
            if in_single {
                idx += 1;
                if ch == b'\'' {
                    in_single = false;
                }
                continue;
            }
            if in_double {
                if ch == b'\\' && idx + 1 < bytes.len() {
                    idx += 2;
                    continue;
                }
                idx += 1;
                if ch == b'"' {
                    in_double = false;
                }
                continue;
            }
            if ch == b'\\' && idx + 1 < bytes.len() {
                idx += 2;
                continue;
            }
            if ch == b'\'' {
                in_single = true;
                idx += 1;
                continue;
            }
            if ch == b'"' {
                in_double = true;
                idx += 1;
                continue;
            }
            if word_should_stop(bytes, idx) {
                break;
            }
            idx += 1;
        }
        if in_single || in_double {
            return Err("Unbalanced quotes in command".to_string());
        }
        if start == idx {
            return Err("Failed to parse command".to_string());
        }
        tokens.push(Tok {
            text: input[start..idx].to_string(),
            kind: TokKind::Word,
        });
    }
    Ok(tokens)
}

fn operator_len(bytes: &[u8], idx: usize) -> Option<usize> {
    let rest = &bytes[idx..];
    if rest.starts_with(b"&&") || rest.starts_with(b"||") || rest.starts_with(b"|&") {
        return Some(2);
    }
    match rest.first() {
        Some(b'|' | b';' | b'&') => Some(1),
        _ => None,
    }
}

fn word_should_stop(bytes: &[u8], idx: usize) -> bool {
    if idx >= bytes.len() {
        return true;
    }
    if bytes[idx].is_ascii_whitespace() {
        return true;
    }
    let rest = &bytes[idx..];
    if rest.starts_with(b"&&") || rest.starts_with(b"||") || rest.starts_with(b"|&") {
        return true;
    }
    matches!(bytes[idx], b'|' | b';' | b'\n')
}

fn join_tokens(tokens: &[Tok]) -> String {
    let mut out = String::new();
    for tok in tokens {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push(' ');
        }
        out.push_str(&tok.text);
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script<'a>(invocation: &'a CommandInvocation) -> &'a str {
        invocation.args.last().expect("script argument")
    }

    fn argv_blob(invocation: &CommandInvocation) -> String {
        format!("{}\0{}", invocation.program, invocation.args.join("\0"))
    }

    #[test]
    fn password_never_enters_argv_even_with_shell_metacharacters() {
        let secret = "p'a;ss\"word$(id)`uname`";
        let invocation = plan_invocation("sudo true", Some(secret)).unwrap();
        let blob = argv_blob(&invocation);
        assert!(!blob.contains(secret));
        assert!(!blob.contains("echo"));
        assert_eq!(invocation.program, "sudo");
        assert_eq!(invocation.args[0], "-S");
        assert_eq!(script(&invocation), "true");
        assert_eq!(invocation.stdin_secret.as_deref(), Some(secret));

        let plain = plan_invocation("sudo true", Some("abc")).unwrap();
        let quoted = plan_invocation("sudo true", Some(secret)).unwrap();
        assert_eq!(plain.args, quoted.args);
    }

    #[test]
    fn strips_sudo_without_breaking_quotes_or_redirections() {
        let cases = [
            (
                "sudo sed -i 's/#PermitRootLogin yes/PermitRootLogin no/' /etc/ssh/sshd_config && sudo systemctl restart sshd",
                "sed -i 's/#PermitRootLogin yes/PermitRootLogin no/' /etc/ssh/sshd_config && systemctl restart sshd",
            ),
            (
                "echo 'net.ipv4.ip_forward=0' | sudo tee -a /etc/sysctl.conf && echo 'net.ipv4.conf.all.send_redirects=0' | sudo tee -a /etc/sysctl.conf && sudo sysctl -p",
                "echo 'net.ipv4.ip_forward=0' | tee -a /etc/sysctl.conf && echo 'net.ipv4.conf.all.send_redirects=0' | tee -a /etc/sysctl.conf && sysctl -p",
            ),
            (
                "sudo find / -type f -perm -002 -exec chmod o-w {} \\; 2>/dev/null",
                "find / -type f -perm -002 -exec chmod o-w {} \\; 2>/dev/null",
            ),
            ("sudo ls 2>&1", "ls 2>&1"),
            ("echo 'sudo' && sudo true", "echo 'sudo' && true"),
            ("FOO=1 sudo id", "FOO=1 id"),
            ("sudo -n true", "true"),
        ];
        for (input, expected) in cases {
            let invocation = plan_invocation(input, Some("secret")).unwrap();
            assert_eq!(script(&invocation), expected, "input: {input}");
            assert!(!argv_blob(&invocation).contains("secret"));
        }
    }

    #[test]
    fn incidental_sudo_text_is_not_elevation() {
        for command in ["echo sudoers", "echo 'sudo'", "visudo --help"] {
            let invocation = plan_invocation(command, Some("secret")).unwrap();
            assert!(invocation.stdin_secret.is_none(), "{command}");
            assert_ne!(invocation.program, "sudo");
            assert!(!argv_blob(&invocation).contains("secret"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn spawned_sudo_task_keeps_secret_out_of_proc_cmdline() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(format!("fulgul-sudo-fake-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let fake = dir.join("sudo");
            std::fs::write(&fake, "#!/bin/sh\nsleep 20\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

            let secret = "CANARY-fulgul-sudo-9f3e-'\"$(id)";
            let mut invocation = plan_invocation("sudo sleep 30", Some(secret)).unwrap();
            assert_eq!(invocation.program, "sudo");
            assert!(!argv_blob(&invocation).contains("CANARY-fulgul-sudo"));
            // Stand-in for sudo so the test can observe a live process without a
            // sudoers policy. Arguments and stdin handling are the production path.
            invocation.program = fake.display().to_string();

            let mut spawned = spawn_invocation(invocation).await.unwrap();
            let pid = spawned.child.id().expect("child pid");
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
            let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
            let cmdline_text = String::from_utf8_lossy(&cmdline);
            let environ_text = String::from_utf8_lossy(&environ);
            assert!(
                !cmdline_text.contains("CANARY-fulgul-sudo"),
                "cmdline leaked secret: {cmdline_text:?}"
            );
            assert!(
                !environ_text.contains("CANARY-fulgul-sudo"),
                "environ leaked secret"
            );
            assert!(cmdline_text.contains("-S"));
            let _ = spawned.child.kill().await;
            let _ = spawned.child.wait().await;
            drop(spawned);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
