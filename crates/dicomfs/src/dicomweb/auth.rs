//! Credentials that the client sends in the `Authorization` header.
//!
//! A token command is a program that prints a bearer token. It runs without a shell, with no
//! input, and without the secrets of the dicomfs environment. It runs first before the mount,
//! again when its token is older than [`MAX_AGE`], and again when the server refuses its
//! token. Only one run happens at a time, and requests that wait for it use its token.

use std::{fmt, process::Stdio, sync::Arc, time::Duration};

use crate::domain::BackendError;
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::header::HeaderValue;
use tokio::{
    io::AsyncReadExt,
    process,
    sync::Mutex,
    time::{Instant, timeout},
};

use crate::dicomweb::ConfigError;

/// Longest run of the token command.
const LIMIT: Duration = Duration::from_secs(60);
/// Age of a token after which the token command runs again.
const MAX_AGE: Duration = Duration::from_secs(300);
/// Most bytes of the output of the token command.
const MAX_OUTPUT: u64 = 64 * 1024;
/// Environment variables that the token command does not get.
const SECRETS: [&str; 2] = ["DICOMFS_PASSWORD", "DICOMFS_TOKEN"];

/// How dicomfs proves its identity to the service. `Debug` hides the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct Auth(Kind);

#[derive(Clone)]
enum Kind {
    Header(HeaderValue),
    Command(Arc<Command>),
}

impl PartialEq for Kind {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Header(a), Self::Header(b)) => a == b,
            (Self::Command(a), Self::Command(b)) => a.argv == b.argv,
            _ => false,
        }
    }
}

impl Eq for Kind {}

/// The `Authorization` value of one request, and the token it came from.
pub(crate) struct Credential {
    pub(crate) value: HeaderValue,
    generation: u64,
}

impl Auth {
    /// A bearer token. Whitespace around it is removed.
    pub fn bearer(token: &str) -> Result<Self, ConfigError> {
        sensitive(&format!("Bearer {}", token.trim()))
            .map(|v| Self(Kind::Header(v)))
            .ok_or(ConfigError::Token)
    }

    /// HTTP Basic authentication (RFC 7617), in UTF-8. The user name must not contain a
    /// colon, and neither value may contain control characters.
    pub fn basic(user: &str, password: &str) -> Result<Self, ConfigError> {
        if user.is_empty() || user.contains(':') || user.chars().any(char::is_control) {
            return Err(ConfigError::User);
        }
        if password.chars().any(char::is_control) {
            return Err(ConfigError::Password);
        }
        let pair = STANDARD.encode(format!("{user}:{password}"));
        sensitive(&format!("Basic {pair}"))
            .map(|v| Self(Kind::Header(v)))
            .ok_or(ConfigError::Password)
    }

    /// A program that prints a bearer token, and its arguments, separated by whitespace.
    /// Quotes and variables have no meaning.
    pub fn command(line: &str) -> Result<Self, ConfigError> {
        let argv: Vec<String> = line.split_whitespace().map(Into::into).collect();
        if argv.is_empty() {
            return Err(ConfigError::TokenCommand("is empty".into()));
        }
        Ok(Self::program(argv, LIMIT, MAX_AGE))
    }

    fn program(argv: Vec<String>, limit: Duration, max_age: Duration) -> Self {
        Self(Kind::Command(Arc::new(Command {
            argv,
            limit,
            max_age,
            token: Mutex::new(None),
        })))
    }

    /// Runs the token command for the first time; other credentials need nothing.
    pub async fn prepare(&self) -> Result<(), ConfigError> {
        match &self.0 {
            Kind::Header(_) => Ok(()),
            Kind::Command(c) => c
                .current()
                .await
                .map(drop)
                .map_err(ConfigError::TokenCommand),
        }
    }

    /// The credential for the next request.
    pub(crate) async fn current(&self) -> Result<Credential, BackendError> {
        match &self.0 {
            Kind::Header(v) => Ok(Credential {
                value: v.clone(),
                generation: 0,
            }),
            Kind::Command(c) => c.current().await.map_err(|e| {
                tracing::warn!("the token command {e}");
                BackendError::Unauthorized
            }),
        }
    }

    /// A new credential after the server refused `used`; `None` when no other one exists.
    pub(crate) async fn renewed(
        &self,
        used: &Credential,
    ) -> Option<Result<Credential, BackendError>> {
        match &self.0 {
            Kind::Header(_) => None,
            Kind::Command(c) => Some(c.renewed(used.generation).await.map_err(|e| {
                tracing::warn!("the token command {e}");
                BackendError::Unauthorized
            })),
        }
    }
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Auth(<hidden>)")
    }
}

fn sensitive(value: &str) -> Option<HeaderValue> {
    let mut v = HeaderValue::try_from(value).ok()?;
    v.set_sensitive(true);
    Some(v)
}

struct Command {
    argv: Vec<String>,
    limit: Duration,
    max_age: Duration,
    token: Mutex<Option<Token>>,
}

struct Token {
    value: HeaderValue,
    at: Instant,
    generation: u64,
}

impl Token {
    fn credential(&self) -> Credential {
        Credential {
            value: self.value.clone(),
            generation: self.generation,
        }
    }
}

impl Command {
    /// The token, run again when it is old. A failed run because of age keeps the old token.
    async fn current(&self) -> Result<Credential, String> {
        let mut slot = self.token.lock().await;
        if let Some(t) = slot.as_mut() {
            if t.at.elapsed() < self.max_age {
                return Ok(t.credential());
            }
            match self.run().await {
                Ok(v) => return Ok(keep(&mut slot, v)),
                Err(e) => {
                    tracing::warn!("the token command {e}; the old token stays in use");
                    t.at = Instant::now();
                    return Ok(t.credential());
                }
            }
        }
        let v = self.run().await?;
        Ok(keep(&mut slot, v))
    }

    /// A new token after the server refused the token of `used`, unless another run already
    /// replaced it.
    async fn renewed(&self, used: u64) -> Result<Credential, String> {
        let mut slot = self.token.lock().await;
        if let Some(t) = slot.as_ref()
            && t.generation != used
        {
            return Ok(t.credential());
        }
        let v = self.run().await?;
        Ok(keep(&mut slot, v))
    }

    fn process(&self) -> process::Command {
        let mut c = process::Command::new(&self.argv[0]);
        c.args(&self.argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        for k in SECRETS {
            c.env_remove(k);
        }
        c
    }

    /// Runs the program once. Errors name the program, never its output.
    async fn run(&self) -> Result<HeaderValue, String> {
        let program = &self.argv[0];
        let mut child = self
            .process()
            .spawn()
            .map_err(|e| format!("{program} cannot start: {e}"))?;
        let mut out = child
            .stdout
            .take()
            .ok_or_else(|| format!("{program} has no output"))?;
        let work = async {
            let mut buf = Vec::new();
            (&mut out)
                .take(MAX_OUTPUT + 1)
                .read_to_end(&mut buf)
                .await
                .map_err(|e| format!("{program} cannot be read: {e}"))?;
            if buf.len() as u64 > MAX_OUTPUT {
                return Err(format!("{program} printed more than {MAX_OUTPUT} bytes"));
            }
            let status = child
                .wait()
                .await
                .map_err(|e| format!("{program} cannot be waited for: {e}"))?;
            if !status.success() {
                return Err(format!("{program} ended with {status}"));
            }
            Ok(buf)
        };
        let buf = timeout(self.limit, work).await.map_err(|_| {
            format!(
                "{program} did not end within {} seconds",
                self.limit.as_secs_f32()
            )
        })??;
        let text = String::from_utf8(buf).map_err(|_| format!("{program} printed no text"))?;
        let token = text.trim();
        if token.is_empty() {
            return Err(format!("{program} printed no token"));
        }
        sensitive(&format!("Bearer {token}"))
            .ok_or_else(|| format!("{program} printed a token that is not a valid header value"))
    }
}

fn keep(slot: &mut Option<Token>, value: HeaderValue) -> Credential {
    let generation = slot.as_ref().map_or(1, |t| t.generation + 1);
    let t = slot.insert(Token {
        value,
        at: Instant::now(),
        generation,
    });
    t.credential()
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::*;

    #[test]
    fn bearer_tokens_are_trimmed_and_hidden() {
        let a = Auth::bearer(" s3cret\n").expect("valid");
        let Kind::Header(v) = &a.0 else {
            panic!("a header");
        };
        assert_eq!(v, "Bearer s3cret");
        assert!(v.is_sensitive());
        assert!(!format!("{a:?}").contains("s3cret"));
        assert!(matches!(Auth::bearer("a\u{7f}b"), Err(ConfigError::Token)));
    }

    #[test]
    fn basic_credentials_follow_rfc_7617() {
        let header = |a: Auth| match a.0 {
            Kind::Header(v) => v,
            Kind::Command(_) => panic!("a header"),
        };
        let a = Auth::basic("Aladdin", "open sesame").expect("valid");
        assert!(!format!("{a:?}").contains("QWxh"));
        let v = header(a);
        assert_eq!(v, "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        assert!(v.is_sensitive());
        let utf8 = Auth::basic("test", "123£").expect("valid");
        assert_eq!(header(utf8), "Basic dGVzdDoxMjPCow==");
        assert!(Auth::basic("u", "").is_ok());
        for user in ["", "a:b", "a\nb"] {
            assert!(
                matches!(Auth::basic(user, "p"), Err(ConfigError::User)),
                "{user:?}"
            );
        }
        assert!(matches!(
            Auth::basic("u", "p\r\n"),
            Err(ConfigError::Password)
        ));
    }

    fn sh(script: &str, counter: &Path, limit: Duration, max_age: Duration) -> Auth {
        let argv = ["sh", "-c", script, &counter.display().to_string()].map(String::from);
        Auth::program(argv.into(), limit, max_age)
    }

    /// Prints `t1`, `t2`, ... and counts its runs in the file `$0`.
    const COUNT: &str = r#"echo x >> "$0"; echo "t$(( $(wc -l < "$0") ))""#;

    fn runs(counter: &Path) -> usize {
        fs::read_to_string(counter).map_or(0, |s| s.lines().count())
    }

    async fn value(a: &Auth) -> Result<String, BackendError> {
        let c = a.current().await?;
        assert!(c.value.is_sensitive());
        Ok(c.value.to_str().expect("text").to_owned())
    }

    #[tokio::test]
    async fn the_command_runs_without_a_shell() {
        let a = Auth::command("  echo  $HOME;x  'y' ").expect("valid");
        a.prepare().await.expect("runs");
        assert_eq!(value(&a).await.expect("token"), "Bearer $HOME;x 'y'");
        assert!(matches!(
            Auth::command(" \t"),
            Err(ConfigError::TokenCommand(_))
        ));
    }

    #[test]
    fn the_command_gets_no_secrets_and_no_input() {
        let Kind::Command(c) = Auth::command("env").expect("valid").0 else {
            panic!("a command");
        };
        let p = c.process();
        let removed: Vec<_> = p
            .as_std()
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_owned())
            .collect();
        assert_eq!(removed, SECRETS.map(std::ffi::OsString::from));
    }

    #[tokio::test]
    async fn failed_runs_name_the_program_and_not_its_output() {
        let dir = tempfile::tempdir().expect("dir");
        let counter = dir.path().join("runs");
        let short = Duration::from_millis(300);
        for (script, want) in [
            ("echo s3cret; exit 3", "exit status: 3"),
            ("exec sleep 5", "did not end within 0.3 seconds"),
            ("exec head -c 70000 /dev/zero", "more than 65536 bytes"),
            ("printf ' \\n'", "no token"),
            ("printf 's3c\\001ret'", "not a valid header value"),
            ("printf '\\377'", "no text"),
        ] {
            let e = sh(script, &counter, short, MAX_AGE)
                .prepare()
                .await
                .expect_err(script)
                .to_string();
            assert!(e.contains("token command sh ") && e.contains(want), "{e}");
            assert!(!e.contains("s3c"), "{e}");
        }
        let e = Auth::command("/nonexistent/x")
            .expect("valid")
            .prepare()
            .await
            .expect_err("missing");
        assert!(e.to_string().contains("/nonexistent/x cannot start"), "{e}");
    }

    #[tokio::test]
    async fn a_slow_command_is_killed() {
        let dir = tempfile::tempdir().expect("dir");
        let pid = dir.path().join("pid");
        let slow = sh(
            r#"echo $$ > "$0"; exec sleep 30"#,
            &pid,
            Duration::from_millis(300),
            MAX_AGE,
        );
        slow.prepare().await.expect_err("slow");
        let stat = format!(
            "/proc/{}/stat",
            fs::read_to_string(&pid).expect("pid").trim()
        );
        let alive = || {
            fs::read_to_string(&stat)
                .is_ok_and(|s| s.rsplit(')').next().is_some_and(|r| !r.starts_with(" Z")))
        };
        for _ in 0..50 {
            if !alive() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the token command still runs");
    }

    #[tokio::test]
    async fn an_old_token_is_replaced_and_kept_when_the_run_fails() {
        let dir = tempfile::tempdir().expect("dir");
        let counter = dir.path().join("runs");
        let fresh = sh(COUNT, &counter, LIMIT, MAX_AGE);
        assert_eq!(value(&fresh).await.expect("token"), "Bearer t1");
        assert_eq!(value(&fresh).await.expect("token"), "Bearer t1");
        assert_eq!(runs(&counter), 1);

        fs::remove_file(&counter).expect("reset");
        let old = sh(COUNT, &counter, LIMIT, Duration::ZERO);
        assert_eq!(value(&old).await.expect("token"), "Bearer t1");
        assert_eq!(value(&old).await.expect("token"), "Bearer t2");

        fs::remove_file(&counter).expect("reset");
        let once = r#"echo x >> "$0"; [ "$(( $(wc -l < "$0") ))" = 1 ] && echo t1 || exit 3"#;
        let failing = sh(once, &counter, LIMIT, Duration::ZERO);
        assert_eq!(value(&failing).await.expect("token"), "Bearer t1");
        assert_eq!(value(&failing).await.expect("kept"), "Bearer t1");
        assert_eq!(runs(&counter), 2);
    }

    #[tokio::test]
    async fn concurrent_refusals_run_the_command_once() {
        let dir = tempfile::tempdir().expect("dir");
        let counter = dir.path().join("runs");
        let a = sh(&format!("sleep 0.1; {COUNT}"), &counter, LIMIT, MAX_AGE);
        let used = a.current().await.expect("first");
        let renewals = (0..8).map(|_| a.renewed(&used));
        for r in futures_util::future::join_all(renewals).await {
            let c = r.expect("renewable").expect("renewed");
            assert_eq!(c.value, "Bearer t2");
        }
        assert_eq!(runs(&counter), 2);

        let fixed = Auth::bearer("t").expect("valid");
        let used = fixed.current().await.expect("fixed");
        assert!(fixed.renewed(&used).await.is_none());
    }
}
