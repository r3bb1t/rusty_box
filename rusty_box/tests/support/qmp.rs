use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use std::{fs, thread};

const TIMEOUT: Duration = Duration::from_secs(10);
const LARGE_MACHINE_STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
pub const CHECKPOINT: &str = "checkpoint";

pub enum SnapshotOperation {
    Save,
    #[allow(dead_code, reason = "only the processor suite also loads snapshots")]
    Load,
}

#[derive(Clone, Copy)]
pub enum TcgThreading {
    Auto,
    #[allow(
        dead_code,
        reason = "only the processor suite exercises maximum-size machines"
    )]
    Single,
}

pub struct Qmp {
    child: Child,
    input: ChildStdin,
    output: Receiver<String>,
}

impl Qmp {
    pub fn launch(directory: &Path, image: &str, memory_mib: u16, extra: &[&str]) -> Self {
        Self::launch_with_threading(directory, image, memory_mib, extra, TcgThreading::Auto)
    }

    pub fn launch_with_threading(
        directory: &Path,
        image: &str,
        memory_mib: u16,
        extra: &[&str],
        threading: TcgThreading,
    ) -> Self {
        Self::launch_inner(
            directory,
            memory_mib,
            &[
                "-blockdev",
                &format!("driver=file,node-name=storage,filename={image}"),
                "-blockdev",
                "driver=qcow2,node-name=carrier,file=storage",
                "-device",
                "ide-hd,drive=carrier,bus=ide.0",
            ],
            extra,
            threading,
        )
    }

    #[allow(
        dead_code,
        reason = "only some fixtures specify an explicit disk graph"
    )]
    pub fn launch_with_disks(
        directory: &Path,
        memory_mib: u16,
        disks: &[&str],
        extra: &[&str],
    ) -> Self {
        Self::launch_inner(directory, memory_mib, disks, extra, TcgThreading::Auto)
    }

    fn launch_inner(
        directory: &Path,
        memory_mib: u16,
        disks: &[&str],
        extra: &[&str],
        threading: TcgThreading,
    ) -> Self {
        let binary =
            std::env::var_os("QEMU_SYSTEM_X86_64").unwrap_or_else(|| "qemu-system-x86_64".into());
        let mut command = Command::new(binary);
        if let Some(data) = std::env::var_os("QEMU_BIOS_DIR") {
            command.arg("-L").arg(data);
        }
        let mut child = command
            .current_dir(directory)
            .args([
                "-machine",
                "pc-i440fx-11.2",
                "-cpu",
                "qemu64",
                "-accel",
                match threading {
                    TcgThreading::Auto => "tcg",
                    TcgThreading::Single => "tcg,thread=single",
                },
                "-smp",
                "1",
                "-m",
                &format!("{memory_mib}M"),
                "-nodefaults",
                "-display",
                "none",
                "-bios",
                "bios.bin",
                "-S",
                "-debugcon",
                "file:debug",
                "-qmp",
                "stdio",
            ])
            .args(disks)
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let pipe = child.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut qmp = Self {
            child,
            input,
            output,
        };
        // QMP sends the greeting before the machine has realized all CPUs.
        let startup_deadline = Instant::now()
            + match threading {
                TcgThreading::Auto => TIMEOUT,
                TcgThreading::Single => LARGE_MACHINE_STARTUP_TIMEOUT,
            };
        let greeting: String = qmp
            .line(startup_deadline)
            .split_ascii_whitespace()
            .collect();
        assert!(greeting.contains(r#""QMP""#), "{greeting}");
        for (field, expected) in [("major", "11"), ("minor", "2"), ("micro", "0")] {
            let (_, rest) = greeting.split_once(&format!(r#""{field}":"#)).unwrap();
            let end = rest.find([',', '}']).unwrap();
            assert_eq!(&rest[..end], expected, "{greeting}");
        }
        qmp.command_until(r#"{"execute":"qmp_capabilities"}"#, startup_deadline);
        qmp
    }

    fn line(&self, deadline: Instant) -> String {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for QMP");
        self.output
            .recv_timeout(remaining)
            .expect("waiting for QMP")
    }

    fn send(&mut self, command: &str) {
        writeln!(self.input, "{command}").unwrap();
        self.input.flush().unwrap();
    }

    pub fn command(&mut self, command: &str) -> String {
        self.command_until(command, Instant::now() + TIMEOUT)
    }

    fn command_until(&mut self, command: &str, deadline: Instant) -> String {
        self.send(command);
        loop {
            let line = self.line(deadline);
            assert!(!line.contains("\"error\""), "{command} returned {line}");
            if line.contains("\"return\"") {
                return line;
            }
        }
    }

    pub fn snapshot(&mut self, operation: SnapshotOperation) {
        self.snapshot_with_devices(operation, "carrier", &["carrier"]);
    }

    pub fn snapshot_with_devices(
        &mut self,
        operation: SnapshotOperation,
        state: &str,
        devices: &[&str],
    ) {
        self.snapshot_tagged(operation, CHECKPOINT, state, devices);
    }

    #[allow(
        dead_code,
        reason = "only the processor suite saves a snapshot under a new tag"
    )]
    pub fn snapshot_save_as(&mut self, tag: &str) {
        self.snapshot_tagged(SnapshotOperation::Save, tag, "carrier", &["carrier"]);
    }

    fn snapshot_tagged(
        &mut self,
        operation: SnapshotOperation,
        tag: &str,
        state: &str,
        devices: &[&str],
    ) {
        for name in devices.iter().copied().chain([tag, state]) {
            assert!(!name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        }
        let execute = match operation {
            SnapshotOperation::Save => "snapshot-save",
            SnapshotOperation::Load => "snapshot-load",
        };
        let deadline = Instant::now() + TIMEOUT;
        self.command_until(
            &format!(
                r#"{{"execute":"{execute}","arguments":{{"job-id":"{CHECKPOINT}","tag":{tag:?},"vmstate":{state:?},"devices":{devices:?}}}}}"#
            ),
            deadline,
        );
        loop {
            let jobs = self.command_until(r#"{"execute":"query-jobs"}"#, deadline);
            if jobs.contains("\"concluded\"") {
                assert!(jobs.contains(&format!("\"{CHECKPOINT}\"")), "{jobs}");
                self.command_until(
                    &format!(r#"{{"execute":"job-dismiss","arguments":{{"id":"{CHECKPOINT}"}}}}"#),
                    deadline,
                );
                return;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    #[allow(
        dead_code,
        reason = "only the processor suite sends a power button event"
    )]
    pub fn powerdown(&mut self) {
        self.send(r#"{"execute":"system_powerdown"}"#);
        let deadline = Instant::now() + TIMEOUT;
        let mut reply = false;
        let mut event = false;
        while !reply || !event {
            let line = self.line(deadline);
            assert!(!line.contains("\"error\""), "{line}");
            reply |= line.contains("\"return\"");
            event |= line.contains("\"POWERDOWN\"");
        }
    }

    #[allow(dead_code, reason = "only the processor suite injects a disk error")]
    pub fn wait_for_io_error(&mut self) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let status = self.command_until(r#"{"execute":"query-status"}"#, deadline);
            if status.contains("\"io-error\"") {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "expected disk I/O error, QEMU reported {status}"
            );
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn quit(mut self) {
        let deadline = Instant::now() + TIMEOUT;
        self.command_until(r#"{"execute":"quit"}"#, deadline);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "QEMU exited with {status}");
                return;
            }
            assert!(Instant::now() < deadline, "QEMU did not exit");
            thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for Qmp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn debug_marker(directory: &Path, expected: &[u8]) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let output = fs::read(directory.join("debug")).unwrap();
        if output == expected {
            return;
        }
        assert!(
            expected.starts_with(&output),
            "unexpected guest marker {output:?}"
        );
        assert!(
            Instant::now() < deadline,
            "no guest marker {expected:?}; read {output:?}"
        );
        thread::sleep(POLL_INTERVAL);
    }
}
