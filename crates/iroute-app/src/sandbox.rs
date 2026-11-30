use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::execution::RunError;
use crate::execution_files::digest;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_STREAM_BYTES: u64 = 64 * 1024;
const CARGO: &str = "/usr/local/cargo/bin/cargo";
pub(crate) const CARGO_ARGS: &[&str] = &[
    CARGO,
    "test",
    "--workspace",
    "--frozen",
    "--target-dir",
    "/tmp/target",
];

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
pub(crate) const EVAL_PUBLIC_ARGS: &[&str] = &[
    CARGO,
    "test",
    "--workspace",
    "--frozen",
    "--no-fail-fast",
    "--target-dir",
    "/tmp/target",
];

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
pub(crate) const EVAL_HIDDEN_ARGS: &[&str] = &[
    CARGO,
    "test",
    "--frozen",
    "--test",
    "iroute_eval_hidden",
    "--target-dir",
    "/tmp/target",
];

pub(crate) struct Docker {
    binary: PathBuf,
    config: tempfile::TempDir,
}

#[derive(Serialize)]
pub(crate) struct CargoOutput {
    pub exit_code: i32,
    pub stdout: LogDigest,
    pub stderr: LogDigest,
    #[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
    #[serde(skip)]
    pub test_failed: bool,
}

#[derive(Serialize)]
pub(crate) struct LogDigest {
    pub captured_bytes: usize,
    pub sha256: String,
    pub truncated: bool,
}

pub(crate) struct CargoStreams {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CargoStreams {
    pub fn summaries(self) -> CargoOutput {
        CargoOutput {
            exit_code: self.exit_code,
            #[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
            test_failed: self.exit_code == 101
                && self
                    .stdout
                    .split(|byte| *byte == b'\n')
                    .any(|line| line.starts_with(b"test result: FAILED. ")),
            stdout: log_digest(self.stdout),
            stderr: log_digest(self.stderr),
        }
    }
}

#[derive(Deserialize)]
struct ImageConfig {
    #[serde(rename = "Volumes")]
    volumes: Option<serde_json::Map<String, serde_json::Value>>,
}

impl Docker {
    pub fn open() -> Result<Self, RunError> {
        let binary = docker_binary().ok_or_else(unavailable)?;
        let config = tempfile::Builder::new()
            .prefix("iroute-docker-config-")
            .tempdir()
            .map_err(|_| RunError::io("Could not initialize private Docker client settings."))?;
        Ok(Self { binary, config })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .env_clear()
            .current_dir(self.config.path())
            .env("HOME", self.config.path())
            .args(["--host", "unix:///var/run/docker.sock", "--config"])
            .arg(self.config.path());
        command
    }

    pub fn inspect_image(&self, image: &str) -> Result<(), RunError> {
        if !valid_image_id(image) {
            return Err(RunError::invalid(
                "invalid_sandbox_image",
                "Specify a trusted local Docker image by its full sha256 image ID.",
            ));
        }
        let mut check = self.command();
        check.args([
            "image",
            "inspect",
            "--format",
            "{{.Id}} {{.Os}} {{json .Config}}",
            image,
        ]);
        let output = capture(check, CONTROL_TIMEOUT).map_err(|_| unavailable())?;
        if !output.status.success() {
            return Err(unavailable());
        }
        let expected = format!("{image} linux ");
        let metadata = std::str::from_utf8(&output.stdout)
            .unwrap_or_default()
            .trim();
        let config = metadata
            .strip_prefix(&expected)
            .and_then(|config| serde_json::from_str::<ImageConfig>(config).ok());
        if !config.is_some_and(|config| config.volumes.is_none_or(|volumes| volumes.is_empty())) {
            return Err(RunError::denied(
                "Cargo sandbox images must be local Linux images without declared volumes.",
            ));
        }
        self.check_resource_limits()
    }

    fn check_resource_limits(&self) -> Result<(), RunError> {
        let mut command = self.command();
        command.args([
            "info",
            "--format",
            "{{.OSType}} {{.MemoryLimit}} {{.SwapLimit}} {{.CPUCfsQuota}} {{.PidsLimit}}",
        ]);
        let output = capture(command, CONTROL_TIMEOUT).map_err(|_| unavailable())?;
        if !output.status.success()
            || std::str::from_utf8(&output.stdout)
                .unwrap_or_default()
                .trim()
                != "linux true true true true"
        {
            return Err(RunError::new(
                8,
                "sandbox_unavailable",
                "Docker cannot enforce the Cargo sandbox resource limits.",
            ));
        }
        Ok(())
    }

    pub fn test(
        &self,
        image: &str,
        stage: &Path,
        name: &str,
        seconds: u64,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<CargoOutput, RunError> {
        Ok(self
            .cargo(image, stage, name, seconds, CARGO_ARGS, cancelled)?
            .summaries())
    }

    pub fn cargo(
        &self,
        image: &str,
        stage: &Path,
        name: &str,
        seconds: u64,
        args: &[&str],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<CargoStreams, RunError> {
        let mut command = self.command();
        command.args(cargo_options(image, stage, name, seconds, args)?);
        let output = match capture_controlled(command, Duration::from_secs(seconds + 15), cancelled)
        {
            Ok(output) => output,
            Err(error) => {
                let mut cleanup = self.command();
                cleanup.args(["container", "rm", "--force", name]);
                let _ = capture(cleanup, CONTROL_TIMEOUT);
                return Err(error);
            }
        };
        let exit_code = output.status.code().ok_or_else(|| {
            RunError::recovery(
                "sandbox_uncertain",
                "The sandbox exit status is unavailable.",
            )
        })?;
        Ok(CargoStreams {
            exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    pub fn isolated_model(
        &self,
        image: &str,
        path: &str,
        input: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, RunError> {
        if !valid_image_id(image) || timeout.is_zero() || input.len() > 256 * 1024 {
            return Err(RunError::budget(
                "The isolated model request exceeds its runtime or input limits.",
            ));
        }
        let name = format!("iroute-model-{}", uuid::Uuid::new_v4());
        let deadline = timeout
            .as_secs()
            .saturating_add(u64::from(timeout.subsec_nanos() != 0))
            .to_string();
        let mut command = self.command();
        command.args([
            "run",
            "--rm",
            "--interactive",
            "--pull=never",
            "--network=none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges=true",
            "--user=65534:65534",
            "--ipc=private",
            "--pids-limit=128",
            "--memory=8g",
            "--memory-swap=8g",
            "--cpus=4",
            "--log-driver=none",
            "--no-healthcheck",
            "--name",
            &name,
            "--tmpfs",
            "/tmp:rw,exec,nosuid,nodev,size=512m,mode=1777",
            "--workdir",
            "/tmp",
            "--entrypoint",
            "/usr/bin/timeout",
            image,
            "-k",
            "2",
            &deadline,
            "/usr/local/bin/python3",
            "-I",
            "-c",
            include_str!("isolated_ollama.py"),
            path,
        ]);
        let output = capture_with_input(command, timeout, &|| false, Some(input));
        let output = match output {
            Ok(output) => output,
            Err(error) => {
                let mut cleanup = self.command();
                cleanup.args(["container", "rm", "--force", &name]);
                let _ = capture(cleanup, CONTROL_TIMEOUT);
                return Err(error);
            }
        };
        if output.status.code() == Some(124) {
            return Err(RunError::budget(
                "The isolated model did not finish before its deadline.",
            ));
        }
        if !output.status.success() || output.stdout.len() as u64 > MAX_STREAM_BYTES {
            return Err(RunError::new(
                3,
                "provider_unavailable",
                "The isolated Ollama image could not serve the bounded request. Check the pinned image and baked-in models.",
            ));
        }
        Ok(output.stdout)
    }
}

pub(crate) fn valid_image_id(image: &str) -> bool {
    image.strip_prefix("sha256:").is_some_and(|hash| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn docker_binary() -> Option<PathBuf> {
    let paths: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/Applications/Docker.app/Contents/Resources/bin/docker",
            "/usr/local/bin/docker",
        ]
    } else if cfg!(target_os = "linux") {
        &["/usr/bin/docker", "/usr/local/bin/docker"]
    } else {
        &[]
    };
    paths.iter().map(PathBuf::from).find(|path| path.is_file())
}

fn unavailable() -> RunError {
    RunError::new(
        8,
        "sandbox_unavailable",
        "Docker or the pinned local Linux image is unavailable. The repository command was blocked.",
    )
}

fn cargo_options(
    image: &str,
    stage: &Path,
    name: &str,
    seconds: u64,
    args: &[&str],
) -> Result<Vec<String>, RunError> {
    let stage = stage
        .to_str()
        .filter(|path| path.starts_with('/') && !path.contains([',', '"', '\n', '\r']))
        .ok_or_else(|| {
            RunError::denied("The sandbox source mount path cannot be represented safely.")
        })?;
    let mount = format!("type=bind,source={stage},target=/source,readonly,bind-recursive=disabled");
    let timeout = format!("{seconds}s");
    Ok([
        "run",
        "--rm",
        "--pull=never",
        "--network=none",
        "--read-only",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges=true",
        "--user=65534:65534",
        "--ipc=private",
        "--pids-limit=128",
        "--memory=1g",
        "--memory-swap=1g",
        "--cpus=2",
        "--log-driver=none",
        "--no-healthcheck",
        "--name",
        name,
        "--mount",
        &mount,
        "--tmpfs",
        "/tmp:rw,exec,nosuid,nodev,size=384m,mode=1777",
        "--workdir",
        "/source",
        "--env",
        "HOME=/tmp",
        "--env",
        "CARGO_HOME=/tmp/cargo",
        "--env",
        "RUSTUP_HOME=/usr/local/rustup",
        "--entrypoint",
        "/usr/bin/timeout",
        image,
        "--kill-after=2s",
        &timeout,
    ]
    .into_iter()
    .chain(args.iter().copied())
    .map(str::to_owned)
    .collect())
}

struct Captured {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn capture(command: Command, timeout: Duration) -> Result<Captured, RunError> {
    capture_controlled(command, timeout, &|| false)
}

fn capture_controlled(
    command: Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<Captured, RunError> {
    capture_with_input(command, timeout, cancelled, None)
}

fn capture_with_input(
    mut command: Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
    input: Option<Vec<u8>>,
) -> Result<Captured, RunError> {
    if cancelled() {
        return Err(batch_cancelled());
    }
    let failed = || RunError::io("Could not execute or observe the Docker client.");
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| failed())?;
    let writer = input.map(|input| {
        let stdin = child.stdin.take();
        thread::spawn(move || stdin.ok_or(io::ErrorKind::BrokenPipe)?.write_all(&input))
    });
    let stdout = read_stream(child.stdout.take().ok_or_else(failed)?);
    let stderr = read_stream(child.stderr.take().ok_or_else(failed)?);
    let deadline = Instant::now() + timeout;
    let status = loop {
        let stop = cancelled();
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if !stop && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                break if stop {
                    Err(batch_cancelled())
                } else if result.is_ok() {
                    Err(RunError::budget(
                        "The Docker sandbox command exceeded its deadline.",
                    ))
                } else {
                    Err(failed())
                };
            }
        }
    };
    let stdout = stdout.join().map_err(|_| failed())?.map_err(|_| failed())?;
    let stderr = stderr.join().map_err(|_| failed())?.map_err(|_| failed())?;
    let status = status?;
    if let Some(writer) = writer {
        let written = writer.join().map_err(|_| failed())?;
        if status.success() {
            written.map_err(|_| failed())?;
        }
    }
    Ok(Captured {
        status,
        stdout,
        stderr,
    })
}

fn batch_cancelled() -> RunError {
    RunError::new(4, "batch_cancelled", "The coding batch was cancelled.")
}

fn read_stream(reader: impl Read + Send + 'static) -> thread::JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut bounded = reader.take(MAX_STREAM_BYTES + 1);
        bounded.read_to_end(&mut bytes)?;
        io::copy(&mut bounded.into_inner(), &mut io::sink())?;
        Ok(bytes)
    })
}

fn log_digest(mut captured: Vec<u8>) -> LogDigest {
    let truncated = captured.len() as u64 > MAX_STREAM_BYTES;
    captured.truncate(MAX_STREAM_BYTES as usize);
    LogDigest {
        captured_bytes: captured.len(),
        sha256: digest(&captured),
        truncated,
    }
}

pub(crate) fn stage_file(root: &Path, path: &str, bytes: &[u8]) -> Result<(), RunError> {
    let target = root.join(path);
    let parent = target
        .parent()
        .ok_or_else(|| RunError::denied("Invalid sandbox source path."))?;
    let write = || -> io::Result<()> {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        for dir in parent.ancestors().take_while(|dir| dir.starts_with(root)) {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
        }
        let mut staged = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        staged.write_all(bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            staged.set_permissions(fs::Permissions::from_mode(0o644))?;
        }
        Ok(())
    };
    write().map_err(|_| RunError::io("Could not populate the private sandbox source snapshot."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_is_pinned_offline_and_the_snapshot_is_the_only_bind_mount() {
        let args = cargo_options(
            "sha256:fixture",
            Path::new("/private/stage"),
            "test-run",
            23,
            CARGO_ARGS,
        )
        .unwrap();
        for setting in [
            "--network=none",
            "--pull=never",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges=true",
            "--user=65534:65534",
        ] {
            assert!(args.iter().any(|arg| arg == setting));
        }
        assert_eq!(
            args.iter().filter(|arg| arg.as_str() == "--mount").count(),
            1
        );
        assert!(args.iter().any(|arg| arg
            == "type=bind,source=/private/stage,target=/source,readonly,bind-recursive=disabled"));
        assert!(
            args.ends_with(
                &CARGO_ARGS
                    .iter()
                    .map(|arg| arg.to_string())
                    .collect::<Vec<_>>()
            )
        );
        assert!(
            cargo_options(
                "image",
                Path::new("/private/stage,readonly=false"),
                "run",
                1,
                CARGO_ARGS,
            )
            .is_err()
        );
    }

    #[test]
    fn captured_logs_are_bounded_and_marked_when_truncated() {
        let bytes = vec![b'x'; MAX_STREAM_BYTES as usize + 50];
        let read = read_stream(io::Cursor::new(bytes)).join().unwrap().unwrap();
        let digest = log_digest(read);
        assert!(digest.truncated);
        assert_eq!(digest.captured_bytes, MAX_STREAM_BYTES as usize);
        assert_eq!(digest.sha256.len(), 64);
    }
}
