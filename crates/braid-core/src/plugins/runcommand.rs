//! `kdeconnect.runcommand` — run a configured command on the other device.
//!
//! Executing a peer's command is powerful, so braid only runs anything when the
//! device is paired *and* the command key exists in the configured list. The
//! key never becomes part of the shell string: the configured command is run
//! verbatim through `sh -c`, and an unknown key is ignored.
//!
//! A run streams back over `kdeconnect.runcommand.output`: one packet opens it
//! with the command line, batches of stdout/stderr lines follow, and a final
//! packet carries the exit status. The same packet type is understood when a
//! peer runs a command for braid, so the UI can show either direction.

use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use braid_proto::{
    CommandEntry, CommandList, Packet, RunCommandList, RunCommandOutput, RunCommandRequest,
};
use tokio::io::{AsyncBufReadExt, AsyncRead};
use tokio::sync::Mutex;

use crate::plugin::{Plugin, PluginContext, PluginMetadata};
use crate::services::LocalCommand;

static METADATA: PluginMetadata = PluginMetadata {
    id: "runcommand",
    name: "Run commands",
    description: "Run configured commands on either device.",
    incoming: &[
        "kdeconnect.runcommand",
        "kdeconnect.runcommand.request",
        "kdeconnect.runcommand.output",
    ],
    outgoing: &[
        "kdeconnect.runcommand",
        "kdeconnect.runcommand.request",
        "kdeconnect.runcommand.output",
    ],
    default_enabled: true,
};

/// How many lines of one command's output are kept for the UI.
///
/// A command that streams forever would otherwise grow without bound; the
/// oldest lines are dropped once a run reaches this size.
const MAX_OUTPUT_LINES: usize = 5000;

/// How many lines travel in one output packet.
const OUTPUT_BATCH: usize = 20;

/// How often a running child is checked for exit or a stop request.
const WAIT_POLL: Duration = Duration::from_millis(100);

/// The next command id handed to a local run. Peers only ever see it echoed.
static NEXT_RUN: AtomicI64 = AtomicI64::new(1);

/// One line a command wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutputLine {
    /// The run this line belongs to.
    pub id: i64,
    /// `stdout` or `stderr`.
    pub stream: String,
    /// The line, without its newline.
    pub line: String,
}

/// One command run, either started locally or reported by a peer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandRun {
    /// The run id shared by every packet.
    pub id: i64,
    /// The command line, when the peer sent one.
    pub command: String,
    /// Whether the process is still running.
    pub running: bool,
    /// Whether it succeeded, once it finished.
    pub success: Option<bool>,
    /// Its exit code, once it finished.
    pub exit_code: Option<i64>,
    /// Everything it wrote.
    pub lines: Vec<CommandOutputLine>,
}

/// Command execution.
#[derive(Debug, Default, Clone)]
pub struct RunCommandPlugin {
    /// Command lists advertised by peers, keyed by device id.
    peer_commands: Arc<Mutex<HashMap<String, BTreeMap<String, CommandEntry>>>>,
    /// Runs per device, newest last.
    runs: Arc<Mutex<HashMap<String, Vec<CommandRun>>>>,
    /// Stop flags for the commands currently executing here, per device.
    cancellations: Arc<Mutex<HashMap<String, Vec<Arc<AtomicBool>>>>>,
}

impl RunCommandPlugin {
    /// Ask a device to run one of its commands.
    pub async fn run(&self, ctx: &PluginContext, key: String) -> Result<()> {
        ctx.send("kdeconnect.runcommand.request", &RunCommandRequest::run(key)).await
    }

    /// Ask a device to stop the commands it is running.
    pub async fn stop(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.runcommand.request", &RunCommandRequest::stop()).await
    }

    /// The runs a device has, newest last.
    pub async fn runs(&self, device_id: &str) -> Vec<CommandRun> {
        self.runs.lock().await.get(device_id).cloned().unwrap_or_default()
    }

    fn command_list(commands: &[LocalCommand]) -> RunCommandList {
        let entries: BTreeMap<String, CommandEntry> = commands
            .iter()
            .map(|command| {
                (
                    command.id.clone(),
                    CommandEntry { name: command.name.clone(), command: command.command.clone() },
                )
            })
            .collect();
        RunCommandList { command_list: CommandList::from_entries(entries) }
    }

    /// The commands a peer advertised, for the UI.
    pub async fn peer_commands(&self, device_id: &str) -> BTreeMap<String, CommandEntry> {
        self.peer_commands.lock().await.get(device_id).cloned().unwrap_or_default()
    }

    /// Send the configured command list to the peer.
    pub async fn advertise(&self, ctx: &PluginContext) -> Result<()> {
        let commands = ctx.services.commands.read().await.clone();
        ctx.send("kdeconnect.runcommand", &Self::command_list(&commands)).await
    }

    /// Ask the peer for its command list.
    pub async fn request(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.runcommand.request", &RunCommandRequest::list()).await
    }

    /// Record one line against a run, opening the run if it is new.
    async fn record_line(&self, device_id: &str, id: i64, stream: &str, line: String) {
        let mut runs = self.runs.lock().await;
        let run = open_run(&mut runs, device_id, id);
        run.lines.push(CommandOutputLine { id, stream: stream.to_owned(), line });
        if run.lines.len() > MAX_OUTPUT_LINES {
            let excess = run.lines.len() - MAX_OUTPUT_LINES;
            run.lines.drain(..excess);
        }
    }

    /// Mark a run finished and remember how it ended.
    async fn finish_run(&self, device_id: &str, id: i64, success: bool, exit_code: Option<i64>) {
        let mut runs = self.runs.lock().await;
        let run = open_run(&mut runs, device_id, id);
        run.running = false;
        run.success = Some(success);
        run.exit_code = exit_code;
    }

    /// Run a configured command here and stream its output to the peer.
    async fn execute(&self, ctx: PluginContext, id: i64, shell: String) {
        let device_id = ctx.device_id().await;

        {
            let mut runs = self.runs.lock().await;
            let run = open_run(&mut runs, &device_id, id);
            run.command = shell.clone();
            run.running = true;
        }

        let started = RunCommandOutput {
            id: Some(id),
            command_started: Some(true),
            command: Some(shell.clone()),
            ..RunCommandOutput::default()
        };
        if let Err(error) = ctx.send("kdeconnect.runcommand.output", &started).await {
            tracing::debug!(%error, "announcing a command run failed");
            return;
        }

        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(&shell)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!(%error, "a remote command could not start");
                self.finish_and_report(&ctx, &device_id, id, false, None).await;
                return;
            }
        };

        let cancel = Arc::new(AtomicBool::new(false));
        self.cancellations.lock().await.entry(device_id.clone()).or_default().push(cancel.clone());

        let mut pumps = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            pumps.push(tokio::spawn(pump(
                stdout,
                "stdout",
                ctx.clone(),
                device_id.clone(),
                id,
                self.runs.clone(),
            )));
        }
        if let Some(stderr) = child.stderr.take() {
            pumps.push(tokio::spawn(pump(
                stderr,
                "stderr",
                ctx.clone(),
                device_id.clone(),
                id,
                self.runs.clone(),
            )));
        }

        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "waiting for a remote command failed");
                    break None;
                }
            }
            if cancel.load(Ordering::SeqCst) {
                let _ = child.start_kill();
                break child.wait().await.ok();
            }
            tokio::time::sleep(WAIT_POLL).await;
        };

        for task in pumps {
            let _ = task.await;
        }
        self.cancellations
            .lock()
            .await
            .entry(device_id.clone())
            .or_default()
            .retain(|flag| !Arc::ptr_eq(flag, &cancel));

        let success = status.as_ref().is_some_and(|status| status.success());
        let exit_code = status.and_then(|status| status.code()).map(i64::from);
        self.finish_and_report(&ctx, &device_id, id, success, exit_code).await;
    }

    /// Record the outcome of a run and tell the peer.
    async fn finish_and_report(
        &self,
        ctx: &PluginContext,
        device_id: &str,
        id: i64,
        success: bool,
        exit_code: Option<i64>,
    ) {
        self.finish_run(device_id, id, success, exit_code).await;
        let finished = RunCommandOutput {
            id: Some(id),
            command_finished: Some(true),
            success: Some(success),
            exit_code,
            ..RunCommandOutput::default()
        };
        if let Err(error) = ctx.send("kdeconnect.runcommand.output", &finished).await {
            tracing::debug!(%error, "reporting a command's exit status failed");
        }
    }

    /// Fold a peer's output packet into the run list.
    async fn record_output(&self, device_id: &str, output: &RunCommandOutput) {
        let Some(id) = output.id else {
            return;
        };
        if output.command_started.unwrap_or(false) {
            let mut runs = self.runs.lock().await;
            let run = open_run(&mut runs, device_id, id);
            run.command = output.command.clone().unwrap_or_default();
            run.running = true;
        }
        for line in output.stdout.clone().unwrap_or_default() {
            self.record_line(device_id, id, "stdout", line).await;
        }
        for line in output.stderr.clone().unwrap_or_default() {
            self.record_line(device_id, id, "stderr", line).await;
        }
        if output.command_finished.unwrap_or(false) {
            self.finish_run(device_id, id, output.success.unwrap_or(true), output.exit_code).await;
        }
    }
}

/// Find a run, appending a fresh one when the id is new.
fn open_run<'a>(
    runs: &'a mut HashMap<String, Vec<CommandRun>>,
    device_id: &str,
    id: i64,
) -> &'a mut CommandRun {
    let device_runs = runs.entry(device_id.to_owned()).or_default();
    if let Some(index) = device_runs.iter().position(|run| run.id == id) {
        return &mut device_runs[index];
    }
    device_runs.push(CommandRun { id, ..CommandRun::default() });
    device_runs.last_mut().expect("a run was just pushed")
}

/// Read a child stream line by line, batching lines into packets.
async fn pump<R>(
    reader: R,
    stream: &'static str,
    ctx: PluginContext,
    device_id: String,
    id: i64,
    runs: Arc<Mutex<HashMap<String, Vec<CommandRun>>>>,
) where
    R: AsyncRead + Unpin,
{
    let mut lines = tokio::io::BufReader::new(reader).lines();
    let mut batch: Vec<String> = Vec::with_capacity(OUTPUT_BATCH);
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                {
                    let mut runs = runs.lock().await;
                    let run = open_run(&mut runs, &device_id, id);
                    run.lines.push(CommandOutputLine {
                        id,
                        stream: stream.to_owned(),
                        line: line.clone(),
                    });
                    if run.lines.len() > MAX_OUTPUT_LINES {
                        let excess = run.lines.len() - MAX_OUTPUT_LINES;
                        run.lines.drain(..excess);
                    }
                }
                batch.push(line);
                if batch.len() >= OUTPUT_BATCH {
                    flush(&ctx, id, stream, &mut batch).await;
                }
            }
            Ok(None) => break,
            Err(error) => {
                tracing::debug!(%error, "reading a command's output failed");
                break;
            }
        }
    }
    flush(&ctx, id, stream, &mut batch).await;
}

/// Send the lines collected so far.
async fn flush(ctx: &PluginContext, id: i64, stream: &str, batch: &mut Vec<String>) {
    if batch.is_empty() {
        return;
    }
    let lines = std::mem::take(batch);
    let mut output = RunCommandOutput {
        id: Some(id),
        command_output: Some(true),
        ..RunCommandOutput::default()
    };
    if stream == "stdout" {
        output.stdout = Some(lines);
    } else {
        output.stderr = Some(lines);
    }
    if let Err(error) = ctx.send("kdeconnect.runcommand.output", &output).await {
        tracing::debug!(%error, "streaming command output failed");
    }
}

#[async_trait]
impl Plugin for RunCommandPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        self.advertise(ctx).await
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.runcommand") {
            let list: RunCommandList =
                serde_json::from_value(serde_json::Value::Object(packet.body))?;
            self.peer_commands
                .lock()
                .await
                .insert(ctx.device_id().await, list.command_list.entries());
            return Ok(());
        }

        if packet.is("kdeconnect.runcommand.output") {
            let output: RunCommandOutput =
                serde_json::from_value(serde_json::Value::Object(packet.body))?;
            let device_id = ctx.device_id().await;
            self.record_output(&device_id, &output).await;
            ctx.emit(crate::manager::ManagerEvent::RunCommandChanged { device_id }).await;
            return Ok(());
        }

        let request: RunCommandRequest =
            serde_json::from_value(serde_json::Value::Object(packet.body))?;
        if request.request_command_list.unwrap_or(false) || request.setup.unwrap_or(false) {
            let commands = ctx.services.commands.read().await.clone();
            return ctx.send("kdeconnect.runcommand", &Self::command_list(&commands)).await;
        }
        if request.stop.unwrap_or(false) {
            let device_id = ctx.device_id().await;
            let flags = self.cancellations.lock().await.remove(&device_id).unwrap_or_default();
            for flag in flags {
                flag.store(true, Ordering::SeqCst);
            }
            return Ok(());
        }

        let Some(key) = request.key else {
            return Ok(());
        };
        if !ctx.device.is_paired().await {
            let device_id = ctx.device_id().await;
            tracing::warn!(device = %device_id, "refusing a command from an unpaired device");
            return Ok(());
        }

        let commands = ctx.services.commands.read().await;
        let Some(command) = commands.iter().find(|command| command.id == key) else {
            tracing::info!(%key, "ignoring an unknown remote command");
            return Ok(());
        };
        let shell = command.command.clone();
        let name = command.name.clone();
        drop(commands);

        tracing::info!(%name, "running a remote command");
        let id = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
        let plugin = self.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            plugin.execute(ctx, id, shell).await;
        });
        Ok(())
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        self.peer_commands.lock().await.remove(&device_id);
        let flags = self.cancellations.lock().await.remove(&device_id).unwrap_or_default();
        for flag in flags {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn advertises_the_configured_commands() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("runcommand").await;
        RunCommandPlugin::default().on_connected(&ctx).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.runcommand");
        let raw = packet.get_str("commandList").unwrap();
        assert!(raw.contains("lock"));
        assert!(raw.contains("loginctl lock-session"));
    }

    #[tokio::test]
    async fn answers_a_list_request() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("runcommand-list").await;
        let mut packet = Packet::new("kdeconnect.runcommand.request");
        packet.set("requestCommandList", serde_json::json!(true));
        RunCommandPlugin::default().handle(&ctx, packet).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.runcommand");
    }

    #[tokio::test]
    async fn records_peer_command_lists() {
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context("runcommand-peer").await;
        let plugin = RunCommandPlugin::default();
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.runcommand","body":{
                "commandList": {"a": {"name":"A","command":"true"}}}}"#,
        )
        .unwrap();
        plugin.handle(&ctx, packet).await.unwrap();
        let commands = plugin.peer_commands(&ctx.device_id().await).await;
        assert_eq!(commands["a"].command, "true");
    }

    #[tokio::test]
    async fn unknown_keys_do_nothing() {
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context("runcommand-unknown").await;
        let mut packet = Packet::new("kdeconnect.runcommand.request");
        packet.set("key", serde_json::json!("definitely-not-configured"));
        RunCommandPlugin::default().handle(&ctx, packet).await.unwrap();
    }

    #[tokio::test]
    async fn peer_output_builds_a_run() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("runcommand-output").await;
        let plugin = RunCommandPlugin::default();
        let device_id = ctx.device_id().await;

        let mut started = Packet::new("kdeconnect.runcommand.output");
        started.set("id", serde_json::json!(7));
        started.set("commandStarted", serde_json::json!(true));
        started.set("command", serde_json::json!("uname -a"));
        plugin.handle(&ctx, started).await.unwrap();
        assert!(matches!(
            events.recv().await.unwrap(),
            crate::manager::ManagerEvent::RunCommandChanged { .. }
        ));

        let mut output = Packet::new("kdeconnect.runcommand.output");
        output.set("id", serde_json::json!(7));
        output.set("commandOutput", serde_json::json!(true));
        output.set("stdout", serde_json::json!(["Linux braid"]));
        output.set("stderr", serde_json::json!(["a warning"]));
        plugin.handle(&ctx, output).await.unwrap();

        let mut finished = Packet::new("kdeconnect.runcommand.output");
        finished.set("id", serde_json::json!(7));
        finished.set("commandFinished", serde_json::json!(true));
        finished.set("success", serde_json::json!(true));
        finished.set("exitCode", serde_json::json!(0));
        plugin.handle(&ctx, finished).await.unwrap();

        let runs = plugin.runs(&device_id).await;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].command, "uname -a");
        assert!(!runs[0].running);
        assert_eq!(runs[0].success, Some(true));
        assert_eq!(runs[0].exit_code, Some(0));
        assert_eq!(runs[0].lines.len(), 2);
        assert_eq!(runs[0].lines[0].stream, "stdout");
        assert_eq!(runs[0].lines[1].stream, "stderr");
    }

    #[tokio::test]
    async fn a_local_run_streams_its_output_and_exit_status() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("runcommand-exec").await;
        let plugin = RunCommandPlugin::default();
        plugin.execute(ctx.clone(), 1, "echo hello; echo oops >&2; exit 3".into()).await;

        let runs = plugin.runs(&ctx.device_id().await).await;
        assert_eq!(runs.len(), 1);
        assert!(!runs[0].running);
        assert_eq!(runs[0].success, Some(false));
        assert_eq!(runs[0].exit_code, Some(3));
        let lines: Vec<(&str, &str)> =
            runs[0].lines.iter().map(|line| (line.stream.as_str(), line.line.as_str())).collect();
        assert!(lines.contains(&("stdout", "hello")));
        assert!(lines.contains(&("stderr", "oops")));

        let mut types = Vec::new();
        while let Ok(packet) = packets.try_recv() {
            types.push(packet.packet_type.clone());
        }
        assert_eq!(types.first().map(String::as_str), Some("kdeconnect.runcommand.output"));
        assert_eq!(types.last().map(String::as_str), Some("kdeconnect.runcommand.output"));
    }

    #[tokio::test]
    async fn a_stop_request_cancels_running_commands() {
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context("runcommand-stop").await;
        let plugin = RunCommandPlugin::default();
        let flag = Arc::new(AtomicBool::new(false));
        plugin
            .cancellations
            .lock()
            .await
            .entry(ctx.device_id().await)
            .or_default()
            .push(flag.clone());

        let mut packet = Packet::new("kdeconnect.runcommand.request");
        packet.set("stop", serde_json::json!(true));
        plugin.handle(&ctx, packet).await.unwrap();

        assert!(flag.load(Ordering::SeqCst));
    }
}
