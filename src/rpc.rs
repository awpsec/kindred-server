use crate::{config::Vm, vm};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::VecDeque, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

pub struct Rpc {
    /// Opaque digest of the selected provider account, never access/refresh tokens.
    pub(crate) context_account: Option<String>,
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    queue: VecDeque<Value>,
    next_id: u64,
}
/// A terminal turn error is not necessarily a broken connection. Preserve the
/// provider's classification so policy/auth/input failures cannot be replayed.
#[derive(Debug)]
pub(crate) struct CodexTurnError {
    message: String,
    pub(crate) retryable: bool,
    pub(crate) routine_retryable: bool,
}
impl CodexTurnError {
    pub(crate) fn from_value(error: &Value) -> Self {
        let info = &error["codexErrorInfo"];
        let retryable = match info.as_str() {
            Some("rateLimitExceeded" | "flexUnavailable" | "serverOverloaded" | "internalServerError") => true,
            Some(_) => false,
            None => ["httpConnectionFailed", "responseStreamConnectionFailed", "responseStreamDisconnected", "responseTooManyFailedAttempts"]
                .iter().any(|kind| info.get(*kind).filter(|v| v.is_object()).is_some_and(|details| {
                    let status = &details["httpStatusCode"];
                    status.is_null() || status.as_u64().is_some_and(|n| n == 408 || n == 429 || (500..600).contains(&n))
                })),
        };
        Self {
            message: error_message(error["message"].as_str().unwrap_or("The provider did not supply an error description.")),
            retryable,
            routine_retryable: match info.as_str() {
                Some("flexUnavailable" | "serverOverloaded" | "internalServerError") => true,
                Some(_) => false,
                None => ["httpConnectionFailed", "responseStreamConnectionFailed", "responseStreamDisconnected"]
                    .iter().any(|kind| info.get(*kind).filter(|v| v.is_object()).is_some_and(|details| {
                        let status = &details["httpStatusCode"];
                        status.is_null() || status.as_u64().is_some_and(|n| matches!(n, 408 | 500 | 502 | 503 | 504))
                    })),
            },
        }
    }
}
impl std::fmt::Display for CodexTurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Codex reported an error: {}", self.message)
    }
}
impl std::error::Error for CodexTurnError {}

fn error_message(message: &str) -> String {
    // RPC error messages can contain an entire upstream HTML challenge page.
    // Never forward its scripts, cookies, or challenge tokens to chat/settings.
    let lower = message.to_ascii_lowercase();
    let forbidden = lower.contains("403 forbidden") || lower.contains("status 403");
    if lower.contains("_cf_chl") || lower.contains("challenge-platform") {
        return format!(
            "OpenAI blocked this request with a browser security check{}.",
            if forbidden { " (HTTP 403)" } else { "" }
        );
    }
    if lower.contains("401 unauthorized") || lower.contains("status 401") {
        return "OpenAI rejected the Codex session (HTTP 401). Check connection in Settings > Connections.".into();
    }
    if forbidden {
        return "OpenAI denied this request (HTTP 403). Check the Codex account's access to this feature.".into();
    }
    if ["<!doctype html", "<html", "<body", "<script", "<style"]
        .iter()
        .any(|tag| lower.contains(tag))
    {
        return "OpenAI returned an error page instead of a valid response.".into();
    }
    let text: String = message
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .take(401)
        .collect();
    let mut bounded: String = text.chars().take(400).collect();
    if text.chars().count() > 400 {
        bounded.push('…');
    }
    bounded.split_whitespace().collect::<Vec<_>>().join(" ")
}
#[cfg(test)]
pub(crate) fn guest_command(binary: &str) -> String {
    scoped_guest_command(binary, "/home/bot/.local/share/kindred/codex")
}
fn codex_home(slot: &str) -> Result<String> {
    let root = "/home/bot/.local/share/kindred";
    if slot.is_empty() {
        return Ok(format!("{root}/codex"));
    }
    let id = uuid::Uuid::parse_str(slot)?;
    anyhow::ensure!(id.to_string() == slot, "Invalid Codex account");
    Ok(format!("{root}/codex-accounts/{id}"))
}
fn scoped_guest_command(binary: &str, home: &str) -> String {
    // The VM config validates binary as a single safe executable path.
    // The package check confirms the complete official runtime and that its
    // helpers start here; it uses no credentials, model calls or Kindred tools.
    let store = if home.ends_with("/codex") {
        ""
    } else {
        "-c cli_auth_credentials_store='\"file\"' "
    };
    let probe = include_str!("../deploy/check-codex.py").replace('\'', "'\"'\"'");
    format!(
        "python3 -c '{probe}' {binary} >/dev/null 2>&1 || exit 78; umask 077; mkdir -p {home} || exit 78; exec env -u CODEX_API_KEY -u OPENAI_API_KEY CODEX_HOME={home} {binary} {store}-c forced_login_method='\"chatgpt\"' -c features.shell_tool=false -c features.unified_exec=false -c web_search='\"disabled\"' app-server"
    )
}

impl Rpc {
    pub async fn connect(config: &Vm, slot: &str) -> Result<Self> {
        let home = codex_home(slot)?;
        // account/read exposes only email/plan on supported app-server versions.
        // Workspace switches can keep the same email, so bind persisted context
        // to the selected account ID in this dedicated guest sign-in store too.
        let code = r#"import hashlib,json,pathlib
try:
 d=json.loads(pathlib.Path('/home/bot/.local/share/kindred/codex/auth.json').read_text())
 a=d.get('tokens',{}).get('account_id')
 print(hashlib.sha256(('kindred-codex-account-v1:'+a).encode()).hexdigest() if isinstance(a,str) and a.strip() else '')
except Exception: print('')
"#;
        let mut probe=vm::ssh(config);
        probe.arg(format!("python3 -c '{}'",code.replace("/home/bot/.local/share/kindred/codex",&home).replace('\'',"'\"'\"'")));
        let identity=vm::capture(probe,None,10,1024).await.ok()
            .and_then(|data|String::from_utf8(data).ok()).map(|s|s.trim().to_owned())
            .filter(|s|s.len()==64&&s.bytes().all(|b|b.is_ascii_hexdigit()));
        let mut cmd = vm::ssh(config);
        // Dedicated guest auth store; never touch the operator's regular Codex installation.
        cmd.arg(scoped_guest_command(&config.codex_binary,&home));
        let mut rpc=Self::spawn(cmd).await?;
        rpc.context_account=identity;
        Ok(rpc)
    }
    pub async fn spawn(mut cmd: Command) -> Result<Self> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .context("start Codex app-server inside the VM")?;
        let mut rpc = Self {
            context_account: if cfg!(test) {Some("synthetic-protocol-fixture".into())} else {None},
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            queue: VecDeque::new(),
            next_id: 0,
        };
        rpc.request("initialize",json!({"clientInfo":{"name":"kindred","title":"Kindred","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}})).await?;
        rpc.send(json!({"method":"initialized","params":{}}))
            .await?;
        Ok(rpc)
    }
    pub async fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        if let Err(error) = async {
            self.input.write_all(&bytes).await?;
            self.input.flush().await
        }
        .await
        {
            if error.kind() == std::io::ErrorKind::BrokenPipe {
                return Err(self.disconnected().await);
            }
            return Err(error.into());
        }
        Ok(())
    }
    async fn read(&mut self) -> Result<Value> {
        // read_until by chunks with a cap; don't permit a runaway peer to allocate forever.
        let mut line = Vec::new();
        loop {
            let available = self.output.fill_buf().await?;
            if available.is_empty() {
                return Err(self.disconnected().await);
            }
            let n = available
                .iter()
                .position(|&x| x == b'\n')
                .map(|n| n + 1)
                .unwrap_or(available.len());
            ensure!(
                line.len() + n <= 8 * 1024 * 1024,
                "Codex frame exceeds limit"
            );
            let done = available[n - 1] == b'\n';
            line.extend_from_slice(&available[..n]);
            self.output.consume(n);
            if done {
                return serde_json::from_slice(&line).context("invalid Codex protocol frame");
            }
        }
    }
    async fn disconnected(&mut self) -> anyhow::Error {
        // SSH propagates the guest's exit code. Classify known startup failures
        // without displaying stderr, which can contain provider credentials.
        let code = tokio::time::timeout(Duration::from_millis(250), self.child.wait())
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|status| status.code());
        anyhow::anyhow!(match code {
            Some(127) =>
                "Codex is not installed on the bot computer. If first setup is still running, wait for it to finish and retry sign-in. Otherwise ask the server administrator to repair the guest software installation.",
            Some(126) =>
                "The bot computer cannot run the installed Codex executable. Ask the server administrator to check its permissions and CPU architecture.",
            Some(78) =>
                "Codex's tool runtime is incomplete or failed its offline check. Memory and other tools cannot run. Ask the server administrator to repair the complete guest Codex package, then retry. Signing in again will not repair this.",
            Some(255) =>
                "Kindred could not keep an SSH connection to the bot computer. Check that the computer is running and its SSH configuration is valid, then retry sign-in.",
            _ =>
                "Codex stopped responding on the bot computer. Try Check connection or sign in again; if it repeats, ask the server administrator to check the guest's Codex installation.",
        })
    }
    pub async fn next(&mut self) -> Result<Value> {
        if let Some(v) = self.queue.pop_front() {
            Ok(v)
        } else {
            self.read().await
        }
    }
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_inner(method, params, false).await
    }
    /// Auxiliary connector sessions never delegate provider prompts or approvals.
    /// A provider challenge stops this call; callers must not retry an uncertain write.
    pub async fn request_guarded(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_inner(method, params, true).await
    }
    async fn request_inner(&mut self, method: &str, params: Value, guarded: bool) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id":id,"method":method,"params":params}))
            .await?;
        tokio::time::timeout(Duration::from_secs(40), async {
            loop {
                let v = self.read().await?;
                if guarded && v.get("id").is_some() && v.get("method").is_some() {
                    self.send(json!({"id":v["id"],"error":{"code":-32601,"message":"Kindred requires interactive provider sign-in outside connector calls; this request is not approved."}})).await?;
                    bail!("The provider requested an additional interactive step. Reconnect in Settings. This call stopped; do not retry an uncertain write.");
                }
                if v["id"] == id && v.get("method").is_none() {
                    if let Some(e) = v.get("error") {
                        bail!(
                            "Codex rejected {method}: {}",
                            error_message(e["message"].as_str().unwrap_or("protocol error"))
                        );
                    }
                    return Ok(v["result"].clone());
                }
                ensure!(
                    self.queue.len() < 1024,
                    "Codex pending frame limit exceeded"
                );
                self.queue.push_back(v);
            }
        })
        .await
        .context("Codex request timed out")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_turn_errors_retry_only_known_temporary_failures() {
        for code in ["cyberPolicy", "misalignmentPolicyViolation", "unauthorized", "badRequest", "contextWindowExceeded", "sessionBudgetExceeded", "usageLimitExceeded", "other"] {
            let error = CodexTurnError::from_value(&json!({"codexErrorInfo":code,"message":"Provider reason"}));
            assert!(!error.retryable, "{code}");
            assert!(error.to_string().contains("Provider reason"));
        }
        for code in ["rateLimitExceeded", "flexUnavailable", "serverOverloaded", "internalServerError"] {
            assert!(CodexTurnError::from_value(&json!({"codexErrorInfo":code})).retryable);
        }
        for kind in ["httpConnectionFailed", "responseStreamConnectionFailed", "responseStreamDisconnected", "responseTooManyFailedAttempts"] {
            for status in [Value::Null, json!(408), json!(429), json!(500), json!(503)] {
                assert!(CodexTurnError::from_value(&json!({"codexErrorInfo":{kind:{"httpStatusCode":status}}})).retryable, "{kind} {status}");
            }
            for status in [json!(400), json!(401), json!(403), json!(404), json!(200), json!("503")] {
                assert!(!CodexTurnError::from_value(&json!({"codexErrorInfo":{kind:{"httpStatusCode":status}}})).retryable, "{kind} {status}");
            }
        }
        assert!(!CodexTurnError::from_value(&json!({"message":"Unknown failure"})).retryable);
        assert!(!CodexTurnError::from_value(&json!({"codexErrorInfo":{"unknownFutureError":{}}})).retryable);
        let error = CodexTurnError::from_value(&json!({"message":"<html>secret challenge</html>","codexErrorInfo":"other"}));
        assert!(!error.to_string().contains("secret"));
    }

    #[test]
    fn upstream_error_pages_are_not_forwarded_and_plain_errors_are_bounded() {
        let challenge = "Request failed with status 403 Forbidden: <html><script>window._cf_chl_opt='private-challenge'</script></html>";
        assert_eq!(
            error_message(challenge),
            "OpenAI blocked this request with a browser security check (HTTP 403)."
        );
        assert!(
            !error_message("status 401 Unauthorized: <html>private-token</html>")
                .contains("private-token")
        );
        assert!(
            error_message("status 403 Forbidden: <html>private-token</html>").contains("HTTP 403")
        );
        assert_eq!(
            error_message("status 502: <HTML><STYLE>private-body</STYLE></HTML>"),
            "OpenAI returned an error page instead of a valid response."
        );
        assert_eq!(
            error_message("Unknown method app/installed"),
            "Unknown method app/installed"
        );
        let bounded = error_message(&"é".repeat(5000));
        assert_eq!(bounded.chars().count(), 401);
        assert!(bounded.ends_with('…'));
    }

    #[cfg(unix)]
    #[test]
    fn named_codex_launch_stops_on_quota_and_never_reads_another_store() {
        let id = crate::db::id();
        assert!(codex_home("../codex").is_err());
        let selected = codex_home(&id).unwrap();
        assert_ne!(selected,codex_home("").unwrap());
        assert!(selected.ends_with(&format!("codex-accounts/{id}")));
        let root=std::env::temp_dir().join(crate::db::id());
        std::fs::create_dir(&root).unwrap();
        let binary=root.join("fixture");
        std::fs::write(&binary,"#!/bin/sh\ntest -z \"$OPENAI_API_KEY$CODEX_API_KEY\" || exit 99\ncat \"$CODEX_HOME/allowance\" || exit 1\nexit 75\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&binary,std::fs::Permissions::from_mode(0o700)).unwrap();
        let home=root.join(id);
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("allowance"),"Work exhausted").unwrap();
        std::fs::write(root.join("allowance"),"Personal available").unwrap();
        let script=scoped_guest_command(binary.to_str().unwrap(),home.to_str().unwrap());
        // Stub the separate offline binary integrity check, then execute the real launcher.
        let result=std::process::Command::new("sh").args(["-c",&format!("python3() {{ return 0; }}; {script}")])
            .env("CODEX_HOME",&root).env("OPENAI_API_KEY","fixture").env("CODEX_API_KEY","fixture").output().unwrap();
        assert_eq!(result.status.code(),Some(75));
        assert_eq!(result.stdout,b"Work exhausted");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn incomplete_runtime_stops_before_starting_provider_or_authentication() {
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("kindred-preflight-{}", crate::db::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let binary = directory.join("codex");
        let marker = directory.join("started");
        std::fs::write(
            &binary,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", &guest_command(binary.to_str().unwrap())]);
        let error = Rpc::spawn(command)
            .await
            .err()
            .expect("incomplete runtime must fail")
            .to_string();
        assert!(
            error.contains("Memory and other tools cannot run"),
            "{error}"
        );
        assert!(!marker.exists(), "must not launch an incomplete provider");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn codex_startup_errors_identify_missing_software_and_ssh_without_leaking_stderr() {
        for (code, expected) in [
            (127, "not installed"),
            (126, "CPU architecture"),
            (78, "Memory and other tools cannot run"),
            (255, "SSH connection"),
            (1, "stopped responding"),
        ] {
            let mut command = Command::new("python3");
            command.args(["-c", "import sys; sys.stdin.readline(); print('private-provider-secret', file=sys.stderr); sys.exit(int(sys.argv[1]))", &code.to_string()]);
            let error = Rpc::spawn(command)
                .await
                .err()
                .expect("startup must fail")
                .to_string();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("private-provider-secret"));
        }
    }
}
