//! Audio sink enumeration and control, for the `systemvolume` plugin.
//!
//! PulseAudio and PipeWire both ship `pactl`, and its `--format=json` output is
//! stable enough to parse. Shelling out avoids a native `libpulse` dependency
//! for what is a handful of calls per session.
//!
//! [`SinkWatcher`] follows `pactl subscribe` so the phone hears about changes
//! made on the desktop instead of waiting for its own next poll.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// How long to let a burst of `pactl` events settle before taking a snapshot.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(100);

/// How many `pactl` writes one volume fade is spread over.
const FADE_STEPS: u32 = 10;

/// One audio sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sink {
    /// Stable sink name, e.g. `alsa_output.pci-0000_00_1f.3.analog-stereo`.
    pub name: String,
    /// Human readable description.
    pub description: String,
    /// Volume as a percentage, 0-100.
    pub volume: i64,
    /// Whether the sink is muted.
    pub muted: bool,
    /// Whether the sink is the active default output.
    pub enabled: bool,
}

/// Where the `kdeconnect.systemvolume` plugin gets its sinks.
#[async_trait]
pub trait SinkProvider: Send + Sync + std::fmt::Debug {
    /// Every sink.
    async fn sinks(&self) -> Result<Vec<Sink>>;
    /// Set a sink's volume, as a percentage.
    async fn set_volume(&self, name: &str, volume: i64) -> Result<()>;
    /// Set a sink's mute state.
    async fn set_muted(&self, name: &str, muted: bool) -> Result<()>;

    /// Make a sink the default output.
    async fn set_default_sink(&self, _name: &str) -> Result<()> {
        anyhow::bail!("no audio sink provider is available")
    }

    /// The default output sink, which calls lower or mute.
    ///
    /// Defaults to failing rather than guessing: a provider that cannot name
    /// the default sink cannot safely change what the user is listening to.
    async fn default_sink(&self) -> Result<Sink> {
        anyhow::bail!("no audio sink provider is available")
    }

    /// The default output's volume, as a percentage.
    ///
    /// Providers should read this without enumerating the sinks when they can:
    /// a call still has to quiet the output when listing sinks fails for an
    /// unrelated reason.
    async fn default_volume(&self) -> Result<i64> {
        Ok(self.default_sink().await?.volume)
    }

    /// Whether the default output is muted.
    async fn default_muted(&self) -> Result<bool> {
        Ok(self.default_sink().await?.muted)
    }

    /// Set the default output sink's volume, as a percentage.
    async fn set_default_volume(&self, _volume: i64) -> Result<()> {
        anyhow::bail!("no audio sink provider is available")
    }

    /// Move the default output to `volume` over roughly `duration`.
    ///
    /// The default implementation sets the level in one step; a provider that
    /// can drive the mixer smoothly overrides it.
    async fn fade_default_volume(&self, volume: i64, _duration: Duration) -> Result<()> {
        self.set_default_volume(volume).await
    }

    /// Set the default output sink's mute state.
    async fn set_default_muted(&self, _muted: bool) -> Result<()> {
        anyhow::bail!("no audio sink provider is available")
    }

    /// Whether the default input (microphone) is muted.
    async fn microphone_muted(&self) -> Result<bool> {
        anyhow::bail!("no microphone provider is available")
    }

    /// Mute or unmute the default input (microphone).
    async fn set_microphone_muted(&self, _muted: bool) -> Result<()> {
        anyhow::bail!("no microphone provider is available")
    }
}

/// `pactl`-backed sink provider.
#[derive(Debug, Clone)]
pub struct PactlSinks {
    program: String,
}

impl Default for PactlSinks {
    fn default() -> Self {
        Self::new()
    }
}

impl PactlSinks {
    /// Use `pactl` from `PATH`.
    pub fn new() -> Self {
        Self { program: "pactl".into() }
    }

    /// Use another program, e.g. a fake `pactl` script in a test.
    pub fn with_program(program: impl Into<String>) -> Self {
        Self { program: program.into() }
    }

    /// Whether `pactl` looks usable, so startup can pick a fallback.
    pub async fn available() -> bool {
        Command::new("pactl")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .map(|status| status.success())
            .unwrap_or(false)
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        let output = Command::new(&self.program)
            .args(args)
            .output()
            .await
            .with_context(|| format!("running {} {}", self.program, args.join(" ")))?;

        if !output.status.success() {
            anyhow::bail!(
                "{} {} failed: {}",
                self.program,
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

#[async_trait]
impl SinkProvider for PactlSinks {
    async fn sinks(&self) -> Result<Vec<Sink>> {
        let json = self.run(&["--format=json", "list", "sinks"]).await?;
        let mut sinks = parse_sinks(&json)?;

        // `pactl get-default-sink` is a separate call. Do not route this
        // through `default_sink()`, which calls `sinks()` and would recurse.
        // On older pactl builds the command fails; mark the first sink then, so
        // the wire always has exactly one enabled sink.
        let default = self
            .run(&["get-default-sink"])
            .await
            .map(|name| name.trim().to_string())
            .ok()
            .filter(|name| !name.is_empty());
        let mut found_default = false;
        for sink in &mut sinks {
            let is_default = default.as_deref() == Some(sink.name.as_str());
            sink.enabled = is_default;
            found_default |= is_default;
        }
        if !found_default && let Some(first) = sinks.first_mut() {
            first.enabled = true;
        }
        Ok(sinks)
    }

    async fn set_volume(&self, name: &str, volume: i64) -> Result<()> {
        let volume = volume.clamp(0, 100);
        self.run(&["set-sink-volume", name, &format!("{volume}%")]).await?;
        Ok(())
    }

    async fn set_muted(&self, name: &str, muted: bool) -> Result<()> {
        self.run(&["set-sink-mute", name, if muted { "1" } else { "0" }]).await?;
        Ok(())
    }

    async fn set_default_sink(&self, name: &str) -> Result<()> {
        self.run(&["set-default-sink", name]).await?;
        Ok(())
    }

    async fn default_sink(&self) -> Result<Sink> {
        let name = self.run(&["get-default-sink"]).await?;
        let name = name.trim();
        self.sinks()
            .await?
            .into_iter()
            .find(|sink| sink.name == name)
            .with_context(|| format!("the default sink {name:?} is not in the sink list"))
    }

    async fn default_volume(&self) -> Result<i64> {
        parse_volume(&self.run(&["get-sink-volume", "@DEFAULT_SINK@"]).await?)
    }

    async fn default_muted(&self) -> Result<bool> {
        parse_mute(&self.run(&["get-sink-mute", "@DEFAULT_SINK@"]).await?)
    }

    async fn set_default_volume(&self, volume: i64) -> Result<()> {
        let volume = volume.clamp(0, 100);
        self.run(&["set-sink-volume", "@DEFAULT_SINK@", &format!("{volume}%")]).await?;
        Ok(())
    }

    /// Step the output down or up in equal increments, so a ring or an
    /// answered call does not click the level from one value to another.
    async fn fade_default_volume(&self, volume: i64, duration: Duration) -> Result<()> {
        let target = volume.clamp(0, 100);
        let start = self.default_volume().await?;
        if start == target {
            return Ok(());
        }
        if duration.is_zero() {
            return self.set_default_volume(target).await;
        }
        let steps = FADE_STEPS;
        let pause = duration / steps;
        for index in 1..=steps {
            let level = start + (target - start) * i64::from(index) / i64::from(steps);
            self.set_default_volume(level).await?;
            if index < steps {
                tokio::time::sleep(pause).await;
            }
        }
        Ok(())
    }

    async fn set_default_muted(&self, muted: bool) -> Result<()> {
        self.run(&["set-sink-mute", "@DEFAULT_SINK@", if muted { "1" } else { "0" }]).await?;
        Ok(())
    }

    async fn microphone_muted(&self) -> Result<bool> {
        parse_mute(&self.run(&["get-source-mute", "@DEFAULT_SOURCE@"]).await?)
    }

    async fn set_microphone_muted(&self, muted: bool) -> Result<()> {
        self.run(&["set-source-mute", "@DEFAULT_SOURCE@", if muted { "1" } else { "0" }]).await?;
        Ok(())
    }
}

/// A provider used when `pactl` is missing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullSinks;

#[async_trait]
impl SinkProvider for NullSinks {
    async fn sinks(&self) -> Result<Vec<Sink>> {
        Ok(Vec::new())
    }

    async fn set_volume(&self, _name: &str, _volume: i64) -> Result<()> {
        anyhow::bail!("no audio sink provider is available")
    }

    async fn set_muted(&self, _name: &str, _muted: bool) -> Result<()> {
        anyhow::bail!("no audio sink provider is available")
    }
}

/// A change among the desktop's own sinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkEvent {
    /// The set of sinks, their descriptions or the default sink changed.
    List(Vec<Sink>),
    /// One sink's volume or mute state changed.
    Changed(Sink),
}

/// Watches `pactl subscribe` for local sink changes.
///
/// This is what lets the phone see a volume change made with the desktop's own
/// keys; without it the phone only updates when it polls, or when braid answers
/// a request.
#[derive(Debug)]
pub struct SinkWatcher {
    events: mpsc::Receiver<SinkEvent>,
    task: JoinHandle<()>,
}

impl SinkWatcher {
    /// Start watching the sinks `provider` reports.
    pub fn spawn(provider: PactlSinks) -> Self {
        let (sender, events) = mpsc::channel(64);
        let task = tokio::spawn(async move {
            if let Err(error) = watch_sinks(provider, sender).await {
                tracing::debug!(%error, "watching audio sinks stopped");
            }
        });
        Self { events, task }
    }

    /// The next change, or `None` once watching has stopped.
    pub async fn recv(&mut self) -> Option<SinkEvent> {
        self.events.recv().await
    }
}

impl Drop for SinkWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start `pactl subscribe`, report the initial list, then diff snapshots after
/// each debounced burst of events.
async fn watch_sinks(provider: PactlSinks, events: mpsc::Sender<SinkEvent>) -> Result<()> {
    let mut child: Child = Command::new(&provider.program)
        .arg("subscribe")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {} subscribe", provider.program))?;
    let stdout = child.stdout.take().context("pactl subscribe has no stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let mut previous = provider.sinks().await?;
    if events.send(SinkEvent::List(previous.clone())).await.is_err() {
        return Ok(());
    }

    // Coalesce bursts: reset the timer on every line, take one snapshot when
    // the events stop. A single volume key press often emits several lines, and
    // each snapshot costs a `pactl --format=json list sinks` process.
    let mut pending = false;
    loop {
        if pending {
            match tokio::time::timeout(WATCH_DEBOUNCE, lines.next_line()).await {
                Ok(Ok(Some(_))) => continue,
                Ok(Ok(None)) => return Ok(()),
                Ok(Err(error)) => return Err(error).context("reading pactl subscribe"),
                Err(_) => {}
            }
            pending = false;
            let current = match provider.sinks().await {
                Ok(current) => current,
                Err(error) => {
                    tracing::debug!(%error, "reading audio sinks after a change failed");
                    continue;
                }
            };
            for event in classify(&previous, &current) {
                if events.send(event).await.is_err() {
                    return Ok(());
                }
            }
            previous = current;
        } else {
            match lines.next_line().await {
                Ok(Some(_)) => pending = true,
                Ok(None) => return Ok(()),
                Err(error) => return Err(error).context("reading pactl subscribe"),
            }
        }
    }
}

/// Compare two snapshots, preferring a full list when its shape changed.
///
/// The event names `pactl subscribe` prints differ between PulseAudio and
/// PipeWire (`sink`/`sink-input`, `change`/`volume`), which is why the caller
/// snapshots on any event and this function decides from the data instead.
fn classify(previous: &[Sink], current: &[Sink]) -> Vec<SinkEvent> {
    let same_shape = previous.len() == current.len()
        && previous.iter().zip(current).all(|(before, after)| {
            before.name == after.name
                && before.description == after.description
                && before.enabled == after.enabled
        });
    if !same_shape {
        return vec![SinkEvent::List(current.to_vec())];
    }

    previous
        .iter()
        .zip(current)
        .filter(|(before, after)| before.volume != after.volume || before.muted != after.muted)
        .map(|(_, after)| SinkEvent::Changed(after.clone()))
        .collect()
}

/// Parse `pactl get-source-mute`, which answers `Mute: yes` or `Mute: no`.
fn parse_mute(value: &str) -> Result<bool> {
    let answer = value
        .split_once(':')
        .map(|(_, answer)| answer.trim())
        .unwrap_or_else(|| value.trim())
        .to_ascii_lowercase();
    match answer.as_str() {
        "yes" => Ok(true),
        "no" => Ok(false),
        other => anyhow::bail!("unexpected pactl mute state {other:?}"),
    }
}

/// Parse `pactl get-sink-volume`, which answers
/// `Volume: front-left: 41943 / 64% / -11.63 dB, front-right: …`.
///
/// The first channel is the level braid reports everywhere else.
fn parse_volume(value: &str) -> Result<i64> {
    let percent = value.split('%').next().unwrap_or_default();
    let number = percent.rsplit('/').next().unwrap_or_default().trim();
    let volume: i64 =
        number.parse().with_context(|| format!("unexpected pactl volume {value:?}"))?;
    Ok(volume.clamp(0, 100))
}

/// Raw `pactl --format=json list sinks` shape. Only the members we use.
#[derive(Debug, Deserialize)]
struct RawSink {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    mute: bool,
    #[serde(default)]
    volume: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct RawChannel {
    #[serde(default)]
    value_percent: String,
}

/// Parse `pactl --format=json list sinks` output.
///
/// `volume` is a map of channel name to `{value, value_percent}`; we report the
/// first channel, which is what `pactl list sinks` shows as "front-left".
pub fn parse_sinks(json: &str) -> Result<Vec<Sink>> {
    let raw: Vec<RawSink> = serde_json::from_str(json).context("parsing pactl sink list")?;

    Ok(raw
        .into_iter()
        .map(|sink| {
            let volume = sink
                .volume
                .as_object()
                .and_then(|channels| channels.values().next())
                .and_then(|channel| serde_json::from_value::<RawChannel>(channel.clone()).ok())
                .and_then(|channel| {
                    channel.value_percent.trim_end_matches('%').trim().parse::<i64>().ok()
                })
                .unwrap_or(0);

            Sink {
                name: sink.name,
                description: sink.description,
                volume: volume.clamp(0, 100),
                muted: sink.mute,
                enabled: true,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_SCRIPT: AtomicU64 = AtomicU64::new(0);

    /// Write an executable fake `pactl` that logs its arguments and answers the
    /// two calls `PactlSinks` makes with the supplied fixtures.
    fn fake_pactl(json: &str, default_sink: Option<&str>) -> (PathBuf, PathBuf) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let directory = std::env::temp_dir().join(format!(
            "braid-pactl-{}-{}-{unique}",
            std::process::id(),
            NEXT_SCRIPT.fetch_add(1, Ordering::Relaxed)
        ));
        // A recycled pid can land on a directory left by an earlier run whose
        // script is still executing; writing that file fails with ETXTBSY.
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let log = directory.join("log");
        let program = directory.join("pactl");

        let default = match default_sink {
            Some(name) => format!("echo '{name}'\n"),
            None => "exit 1\n".to_owned(),
        };
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
             case \"$1\" in\n\
               --format=json) cat <<'JSON'\n{}\nJSON\n;;\n\
               get-default-sink) {};;\n\
               get-sink-volume) echo 'Volume: front-left: 41943 /  64% / -11.63 dB,   front-right: 41943 /  64% / -11.63 dB';;\n\
               get-sink-mute|get-source-mute) echo 'Mute: no';;\n\
               *) exit 0;;\n\
             esac\n",
            log.display(),
            json,
            default,
        );
        let mut file = std::fs::File::create(&program).unwrap();
        file.write_all(script.as_bytes()).unwrap();
        drop(file);
        let mut permissions = std::fs::metadata(&program).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&program, permissions).unwrap();
        (program, log)
    }

    fn sample_json() -> &'static str {
        r#"[
          {"name":"speakers","description":"Built-in Speakers","mute":false,
           "volume":{"front-left":{"value":39322,"value_percent":"60%"}}},
          {"name":"headphones","description":"WH-1000XM4","mute":true,
           "volume":{"mono":{"value":65536,"value_percent":"100%"}}}
        ]"#
    }

    fn logged(log: &Path) -> String {
        std::fs::read_to_string(log).unwrap_or_default()
    }

    #[test]
    fn parses_a_typical_sink_list() {
        let sinks = parse_sinks(sample_json()).unwrap();
        assert_eq!(sinks.len(), 2);
        assert_eq!(sinks[0].name, "speakers");
        assert_eq!(sinks[0].description, "Built-in Speakers");
        assert_eq!(sinks[0].volume, 60);
        assert!(!sinks[0].muted);
        assert_eq!(sinks[1].volume, 100);
        assert!(sinks[1].muted);
        // `parse_sinks` has no default information; the provider sets it.
        assert!(sinks[1].enabled);
    }

    #[test]
    fn tolerates_missing_and_odd_members() {
        let sinks = parse_sinks(
            r#"[{"name":"a"},{"name":"b","volume":{"front-left":{"value_percent":"nonsense"}},"mute":true}]"#,
        )
        .unwrap();
        assert_eq!(sinks[0].volume, 0);
        assert_eq!(sinks[1].volume, 0);
        assert!(sinks[1].muted);
    }

    #[test]
    fn rejects_broken_json() {
        assert!(parse_sinks("not json").is_err());
    }

    #[test]
    fn parses_the_mute_answer_pactl_gives() {
        assert!(parse_mute("Mute: yes\n").unwrap());
        assert!(!parse_mute("Mute: no\n").unwrap());
        // Older pactl builds print the bare answer.
        assert!(parse_mute("yes").unwrap());
        assert!(parse_mute("maybe").is_err());
    }

    #[test]
    fn parses_the_volume_answer_pactl_gives() {
        assert_eq!(
            parse_volume(
                "Volume: front-left: 41943 /  64% / -11.63 dB,   \
                 front-right: 41943 /  64% / -11.63 dB\n        balance 0.00\n"
            )
            .unwrap(),
            64
        );
        assert_eq!(parse_volume("Volume: mono: 65536 / 100% / 0.00 dB\n").unwrap(), 100);
        assert!(parse_volume("Volume: mono: quiet").is_err());
    }

    #[test]
    fn a_new_provider_runs_the_pactl_binary() {
        // A provider with an empty program name fails every `pactl` call with
        // "No such file or directory", which silently disables volume control
        // for calls while everything else keeps working.
        assert_eq!(PactlSinks::new().program, "pactl");
        assert_eq!(PactlSinks::default().program, "pactl");
    }

    #[tokio::test]
    async fn reads_the_default_output_without_listing_sinks() {
        let (program, log) = fake_pactl(sample_json(), Some("speakers"));
        let sinks = PactlSinks::with_program(program.to_string_lossy().into_owned());

        assert_eq!(sinks.default_volume().await.unwrap(), 64);
        assert!(!sinks.default_muted().await.unwrap());

        let log = logged(&log);
        assert!(log.contains("get-sink-volume @DEFAULT_SINK@"), "{log}");
        assert!(log.contains("get-sink-mute @DEFAULT_SINK@"), "{log}");
        assert!(!log.contains("list sinks"), "reading the level must not enumerate sinks: {log}");
    }

    #[tokio::test]
    async fn fades_the_default_output_in_steps() {
        let (program, log) = fake_pactl(sample_json(), Some("speakers"));
        let sinks = PactlSinks::with_program(program.to_string_lossy().into_owned());

        sinks.fade_default_volume(16, Duration::from_millis(1)).await.unwrap();

        let log = logged(&log);
        let writes: Vec<&str> =
            log.lines().filter(|line| line.starts_with("set-sink-volume @DEFAULT_SINK@")).collect();
        assert_eq!(writes.len(), FADE_STEPS as usize, "{log}");
        assert_eq!(writes.last().copied(), Some("set-sink-volume @DEFAULT_SINK@ 16%"));
        // Every step but the last has to land strictly between where the fade
        // started (64% from the fixture) and the target, or the "fade" is a
        // single abrupt jump.
        let levels: Vec<i64> = writes
            .iter()
            .filter_map(|line| line.rsplit(' ').next()?.trim_end_matches('%').parse().ok())
            .collect();
        assert!(
            levels.iter().any(|level| *level > 16 && *level < 64),
            "the fade must pass through intermediate levels: {log}"
        );
    }

    #[tokio::test]
    async fn mutes_and_unmutes_the_default_microphone() {
        // Answering a call must silence the default input, which is what the
        // reported bug was missing. The command has to name `@DEFAULT_SOURCE@`,
        // because muting a specific source would leave the live one open.
        let (program, log) = fake_pactl(sample_json(), Some("speakers"));
        let sinks = PactlSinks::with_program(program.to_string_lossy().into_owned());

        SinkProvider::set_microphone_muted(&sinks, true).await.unwrap();
        SinkProvider::set_microphone_muted(&sinks, false).await.unwrap();
        assert!(!SinkProvider::microphone_muted(&sinks).await.unwrap());

        let log = logged(&log);
        assert!(log.contains("set-source-mute @DEFAULT_SOURCE@ 1"), "{log}");
        assert!(log.contains("set-source-mute @DEFAULT_SOURCE@ 0"), "{log}");
        assert!(log.contains("get-source-mute @DEFAULT_SOURCE@"), "{log}");
    }

    #[tokio::test]
    async fn mutes_and_unmutes_the_default_output() {
        let (program, log) = fake_pactl(sample_json(), Some("speakers"));
        let sinks = PactlSinks::with_program(program.to_string_lossy().into_owned());

        sinks.set_default_muted(true).await.unwrap();
        sinks.set_default_muted(false).await.unwrap();

        let log = logged(&log);
        assert!(log.contains("set-sink-mute @DEFAULT_SINK@ 1"), "{log}");
        assert!(log.contains("set-sink-mute @DEFAULT_SINK@ 0"), "{log}");
    }

    #[tokio::test]
    async fn marks_the_default_sink_from_pactl() {
        let (program, log) = fake_pactl(sample_json(), Some("headphones"));
        let sinks =
            PactlSinks::with_program(program.to_string_lossy().into_owned()).sinks().await.unwrap();

        assert!(!sinks[0].enabled);
        assert!(sinks[1].enabled);
        let log = logged(&log);
        assert!(log.contains("--format=json list sinks"), "{log}");
        assert!(log.contains("get-default-sink"), "{log}");
    }

    #[tokio::test]
    async fn falls_back_to_the_first_sink_when_the_default_is_unknown() {
        let (program, _log) = fake_pactl(sample_json(), None);
        let sinks =
            PactlSinks::with_program(program.to_string_lossy().into_owned()).sinks().await.unwrap();
        assert!(sinks[0].enabled);
        assert!(!sinks[1].enabled);
    }

    #[tokio::test]
    async fn sets_the_default_sink() {
        let (program, log) = fake_pactl(sample_json(), Some("speakers"));
        PactlSinks::with_program(program.to_string_lossy().into_owned())
            .set_default_sink("headphones")
            .await
            .unwrap();
        assert!(logged(&log).contains("set-default-sink headphones"));
    }

    #[tokio::test]
    async fn null_provider_reports_nothing_and_refuses_control() {
        let sinks = NullSinks.sinks().await.unwrap();
        assert!(sinks.is_empty());
        assert!(NullSinks.set_volume("a", 10).await.is_err());
        assert!(NullSinks.set_muted("a", true).await.is_err());
        assert!(NullSinks.set_default_sink("a").await.is_err());
    }

    #[test]
    fn watcher_classifies_volume_changes_as_sink_updates() {
        let before = parse_sinks(sample_json()).unwrap();
        let mut after = before.clone();
        after[0].volume = 75;
        after[1].muted = false;

        let events = classify(&before, &after);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], SinkEvent::Changed(after[0].clone()));
        assert_eq!(events[1], SinkEvent::Changed(after[1].clone()));
    }

    #[test]
    fn watcher_classifies_shape_and_default_changes_as_a_new_list() {
        let before = parse_sinks(sample_json()).unwrap();

        let mut renamed = before.clone();
        renamed[1].description = "Different headphones".into();
        assert_eq!(classify(&before, &renamed), vec![SinkEvent::List(renamed.clone())]);

        let mut defaulted = before.clone();
        defaulted[0].enabled = false;
        defaulted[1].enabled = true;
        assert_eq!(classify(&before, &defaulted), vec![SinkEvent::List(defaulted.clone())]);

        let mut removed = before.clone();
        removed.pop();
        assert_eq!(classify(&before, &removed), vec![SinkEvent::List(removed.clone())]);
    }

    #[test]
    fn watcher_ignores_an_unchanged_snapshot() {
        let sinks = parse_sinks(sample_json()).unwrap();
        assert!(classify(&sinks, &sinks).is_empty());
    }
}
