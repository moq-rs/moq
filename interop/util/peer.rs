use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::task::JoinSet;

#[derive(Debug, Default)]
struct Output {
    /// Only what it has printed to stdout.
    lines: Vec<String>,
    /// That and stderr.
    log: Vec<String>,
}

/// A program of the other implementation. It never outlives its test, and its log is
/// shown if the test fails.
#[derive(Debug)]
pub struct Peer {
    name: String,
    child: Child,
    output: Arc<Mutex<Output>>,
    changed: watch::Receiver<()>,
    readers: JoinSet<()>,
}

impl Peer {
    pub fn start(program: &Path, args: impl IntoIterator<Item = String>) -> Result<Self> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("{} (see interop/README.md)", program.display()))?;
        let output = Arc::new(Mutex::new(Output::default()));
        let (change, changed) = watch::channel(());
        let mut readers = JoinSet::new();
        let stdout = child.stdout.take().context("no stdout")?;
        let stderr = child.stderr.take().context("no stderr")?;
        readers.spawn(read(stdout, true, output.clone(), change.clone()));
        readers.spawn(read(stderr, false, output.clone(), change));
        let name = program.file_name().unwrap_or_default();
        Ok(Self {
            name: name.to_string_lossy().into_owned(),
            child,
            output,
            changed,
            readers,
        })
    }

    /// What it has printed so far, without its log.
    pub fn lines(&self) -> Vec<String> {
        self.output.lock().unwrap().lines.clone()
    }

    /// Until it prints or logs a line with this text.
    pub async fn wait_for(&mut self, text: &str) -> Result<()> {
        loop {
            self.changed.mark_unchanged();
            if self.has_logged(text) {
                return Ok(());
            }
            let more = self.changed.changed().await;
            more.with_context(|| format!("{} has ended without {text:?}", self.name))?;
        }
    }

    /// Whether it has printed or logged a line with this text.
    pub fn has_logged(&self, text: &str) -> bool {
        let output = self.output.lock().unwrap();
        output.log.iter().any(|line| line.contains(text))
    }

    /// Types a line.
    pub async fn say(&mut self, line: &str) -> Result<()> {
        let stdin = self.child.stdin.as_mut().context("no stdin")?;
        stdin.write_all(format!("{line}\n").as_bytes()).await?;
        Ok(stdin.flush().await?)
    }

    /// `name` is that of the signal, like "USR1".
    pub async fn signal(&self, name: &str) -> Result<()> {
        let id = self.child.id().context("it has ended")?;
        let mut kill = Command::new("kill");
        kill.args([format!("-{name}"), id.to_string()]);
        ensure!(kill.status().await?.success(), "kill -{name} {id}");
        Ok(())
    }

    /// Until it ends by itself. Returns what it has printed.
    pub async fn finish(&mut self) -> Result<(ExitStatus, Vec<String>)> {
        let status = self.child.wait().await?;
        while self.readers.join_next().await.is_some() {}
        Ok((status, self.lines()))
    }

    /// The same, and it must have succeeded.
    pub async fn succeed(&mut self) -> Result<Vec<String>> {
        let (status, lines) = self.finish().await?;
        ensure!(status.success(), "{}: {status}", self.name);
        Ok(lines)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        // The tests catch this and show it only if they fail.
        eprintln!("--- log of {}", self.name);
        for line in &self.output.lock().unwrap().log {
            eprintln!("{line}");
        }
    }
}

async fn read(
    from: impl AsyncRead + Unpin,
    is_stdout: bool,
    output: Arc<Mutex<Output>>,
    change: watch::Sender<()>,
) {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    while from
        .read_until(b'\n', &mut line)
        .await
        .is_ok_and(|length| length > 0)
    {
        let text = String::from_utf8_lossy(&line).trim_end().to_owned();
        {
            let mut output = output.lock().unwrap();
            if is_stdout {
                output.lines.push(text.clone());
            }
            output.log.push(text);
        }
        line.clear();
        change.send_replace(());
    }
}
