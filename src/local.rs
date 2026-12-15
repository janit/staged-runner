//! This host's runners: what state each is in, and starting and stopping them.
//!
//! A runner is stopped by sending SIGINT to its Runner.Listener. The listener
//! then ends its session with GitHub, so the runner shows offline at once and
//! is given no more jobs. A plain kill leaves the session open for minutes.

use crate::config::Kind;
use crate::stages::State;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

pub trait Runners {
    fn state(&mut self, runner: &str) -> State;
    fn start(&mut self, runner: &str) -> Result<(), String>;
    fn stop(&mut self, runner: &str) -> Result<(), String>;

    /// Read the state once more, as late as possible, and stop only if the
    /// runner is still idle: a job may have arrived since the loop's own
    /// read. A runner that is busy, gone or cannot be read is left alone.
    /// True if the stop signal went out.
    fn stop_if_idle(&mut self, runner: &str) -> Result<bool, String> {
        match self.state(runner) {
            State::Idle => self.stop(runner).map(|()| true),
            _ => Ok(false),
        }
    }
}

pub fn for_kind(kind: Kind, root: Option<PathBuf>) -> Box<dyn Runners> {
    match kind {
        Kind::Docker => Box::new(Docker::default()),
        Kind::Native => Box::new(Native {
            root: root.unwrap_or_default(),
            sys: System::new(),
        }),
    }
}

/// Runs a program within a time limit and returns its stdout; the real one
/// shells out, tests pass a stand-in so they need no Docker.
type Exec = Box<dyn FnMut(Duration, &str, &[&str]) -> Result<String, String>>;

/// Containers named after the runner. Create them with no restart policy:
/// this program decides when they run.
pub struct Docker {
    exec: Exec,
}

impl Default for Docker {
    fn default() -> Self {
        Docker {
            exec: Box::new(output_within),
        }
    }
}

impl Docker {
    #[cfg(test)]
    fn with_exec(exec: Exec) -> Docker {
        Docker { exec }
    }
}

impl Runners for Docker {
    fn state(&mut self, runner: &str) -> State {
        let running = match (self.exec)(
            COMMAND_WAIT,
            "docker",
            &[
                "inspect",
                "--type",
                "container",
                "-f",
                "{{.State.Running}}",
                runner,
            ],
        ) {
            Ok(out) => out.trim() == "true",
            Err(_) => return State::Down,
        };
        if !running {
            return State::Stopped;
        }
        match (self.exec)(COMMAND_WAIT, "docker", &["top", runner]) {
            Ok(out) if out.contains("Runner.Worker") => State::Busy,
            Ok(_) => State::Idle,
            Err(_) => State::Down,
        }
    }

    fn start(&mut self, runner: &str) -> Result<(), String> {
        (self.exec)(COMMAND_WAIT, "docker", &["start", runner]).map(drop)
    }

    fn stop(&mut self, runner: &str) -> Result<(), String> {
        // The pattern's brackets keep pkill from matching its own command line.
        let _ = (self.exec)(
            COMMAND_WAIT,
            "docker",
            &[
                "exec",
                runner,
                "pkill",
                "-INT",
                "-f",
                "[b]in/Runner.Listener",
            ],
        );
        // Marks it stopped in Docker; if the listener ignored INT, this ends it.
        (self.exec)(STOP_WAIT, "docker", &["stop", "-t", "30", runner]).map(drop)
    }
}

/// actions-runner directories at <root>/<runner>, started with run.sh.
pub struct Native {
    root: PathBuf,
    sys: System,
}

impl Native {
    fn dir(&self, runner: &str) -> PathBuf {
        self.root.join(runner)
    }

    /// The pid of the runner's Runner.Listener and whether a Runner.Worker runs.
    fn processes(&mut self, dir: &Path) -> (Option<u32>, bool) {
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_exe(UpdateKind::Always)
                .with_cmd(UpdateKind::Always),
        );
        let bin = std::fs::canonicalize(dir.join("bin")).unwrap_or_else(|_| dir.join("bin"));
        let (mut listener, mut worker) = (None, false);
        for (pid, p) in self.sys.processes() {
            // The executable, or for a script its first two arguments.
            let is = |name: &str| {
                let want = bin.join(name);
                p.exe() == Some(want.as_path())
                    || p.cmd().iter().take(2).any(|a| Path::new(a) == want)
            };
            if is("Runner.Listener") {
                listener = Some(pid.as_u32());
            } else if is("Runner.Worker") {
                worker = true;
            }
        }
        (listener, worker)
    }
}

impl Runners for Native {
    fn state(&mut self, runner: &str) -> State {
        let dir = self.dir(runner);
        if !dir.join("run.sh").is_file() || !dir.join(".runner").is_file() {
            return State::Down;
        }
        match self.processes(&dir) {
            (_, true) => State::Busy,
            (Some(_), false) => State::Idle,
            (None, false) => State::Stopped,
        }
    }

    fn start(&mut self, runner: &str) -> Result<(), String> {
        let dir = self.dir(runner);
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("staged-runner.log"))
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let err = log.try_clone().map_err(|e| e.to_string())?;
        let mut child = Command::new(dir.join("run.sh"))
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(err)
            // Its own group, so a signal to this program does not reach it.
            .process_group(0)
            .spawn()
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        std::thread::spawn(move || child.wait());
        Ok(())
    }

    fn stop(&mut self, runner: &str) -> Result<(), String> {
        let dir = self.dir(runner);
        match self.processes(&dir).0 {
            Some(pid) => output("kill", &["-INT", &pid.to_string()]).map(drop),
            None => Ok(()),
        }
    }
}

/// Longest a command may take; a hung docker CLI must not stop the loop.
const COMMAND_WAIT: Duration = Duration::from_secs(20);
/// docker stop waits up to 30 s for the runner, then kills it.
const STOP_WAIT: Duration = Duration::from_secs(45);

fn output(program: &str, args: &[&str]) -> Result<String, String> {
    output_within(COMMAND_WAIT, program, args)
}

fn output_within(limit: Duration, program: &str, args: &[&str]) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut out);
            }
            String::from_utf8_lossy(&out).into_owned()
        })
    };
    let stdout = read(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = read(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{program} {}: no answer in {limit:?}",
                    args.join(" ")
                ));
            }
            Err(e) => return Err(format!("{program}: {e}")),
        }
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if status.success() {
        Ok(stdout)
    } else {
        Err(format!("{program} {}: {}", args.join(" "), stderr.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Memory, tick};
    use crate::config::Host;
    use crate::stages;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::rc::Rc;

    /// The stop wait, as in the fleet file.
    const WAIT: Duration = Duration::from_secs(180);

    fn temp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("staged-runner-test-{tag}-{}", std::process::id()))
    }

    fn host(name: &str, runners: u32, kind: Kind, root: Option<PathBuf>) -> Host {
        Host {
            name: name.into(),
            endpoint: "http://x".into(),
            runners,
            listen: None,
            kind,
            root,
        }
    }

    /// A stand-in for the docker CLI: each container is
    /// (running, running a job, readable) and `calls` records every command.
    #[derive(Default)]
    struct Sim {
        calls: Vec<String>,
        containers: HashMap<String, (bool, bool, bool)>,
    }

    impl Sim {
        fn set(&mut self, runner: &str, running: bool, worker: bool, readable: bool) {
            self.containers
                .insert(runner.to_string(), (running, worker, readable));
        }
    }

    fn sim_docker(sim: Rc<RefCell<Sim>>) -> Docker {
        Docker::with_exec(Box::new(
            move |_limit: Duration, program: &str, args: &[&str]| {
                let mut sim = sim.borrow_mut();
                sim.calls.push(format!("{program} {}", args.join(" ")));
                let Some(name) = args
                    .iter()
                    .find(|a| sim.containers.contains_key(**a))
                    .map(|a| a.to_string())
                else {
                    return Ok(String::new());
                };
                let (running, worker, readable) = sim.containers[&name];
                if !readable {
                    return Err("docker: cannot connect to the daemon".into());
                }
                match args.first().copied() {
                    Some("inspect") => Ok(format!("{running}\n")),
                    Some("top") => Ok(format!(
                        "PID CMD\n1 ./bin/{}\n",
                        if worker {
                            "Runner.Worker"
                        } else {
                            "Runner.Listener"
                        }
                    )),
                    Some("stop") => {
                        sim.containers.get_mut(&name).unwrap().0 = false;
                        Ok(String::new())
                    }
                    _ => Ok(String::new()),
                }
            },
        ))
    }

    /// The calls that would end a runner: INT to the listener, docker stop.
    fn stop_signals(sim: &Rc<RefCell<Sim>>) -> Vec<String> {
        sim.borrow()
            .calls
            .iter()
            .filter(|c| c.contains("pkill") || c.split(' ').nth(1) == Some("stop"))
            .cloned()
            .collect()
    }

    #[test]
    fn docker_stop_reads_the_state_again_and_sends_int_then_stops_the_container() {
        let sim = Rc::new(RefCell::new(Sim::default()));
        sim.borrow_mut().set("runner-A-1", true, false, true);
        let mut docker = sim_docker(sim.clone());
        assert_eq!(docker.state("runner-A-1"), State::Idle);
        sim.borrow_mut().calls.clear();
        assert!(docker.stop_if_idle("runner-A-1").unwrap());
        let signals = stop_signals(&sim);
        assert!(
            signals
                .iter()
                .any(|c| c.contains("pkill") && c.contains("-INT")),
            "{signals:?}"
        );
        assert!(
            signals.iter().any(|c| c.contains("stop -t 30")),
            "{signals:?}"
        );
        assert_eq!(docker.state("runner-A-1"), State::Stopped);
    }

    #[test]
    fn a_docker_runner_that_took_a_job_between_the_read_and_the_signal_is_left_alone() {
        let sim = Rc::new(RefCell::new(Sim::default()));
        sim.borrow_mut().set("runner-A-1", true, false, true);
        let mut docker = sim_docker(sim.clone());
        assert_eq!(docker.state("runner-A-1"), State::Idle); // the loop's read
        sim.borrow_mut().set("runner-A-1", true, true, true); // GitHub hands it a job
        sim.borrow_mut().calls.clear();
        assert!(!docker.stop_if_idle("runner-A-1").unwrap());
        assert!(stop_signals(&sim).is_empty());
        assert_eq!(docker.state("runner-A-1"), State::Busy);
        // With the job done, the stop does go through.
        sim.borrow_mut().set("runner-A-1", true, false, true);
        assert!(docker.stop_if_idle("runner-A-1").unwrap());
        assert!(!stop_signals(&sim).is_empty());
    }

    #[test]
    fn a_docker_runner_that_cannot_be_read_is_left_alone() {
        let sim = Rc::new(RefCell::new(Sim::default()));
        sim.borrow_mut().set("runner-A-1", true, false, false);
        let mut docker = sim_docker(sim.clone());
        assert_eq!(docker.state("runner-A-1"), State::Down);
        sim.borrow_mut().calls.clear();
        assert!(!docker.stop_if_idle("runner-A-1").unwrap());
        assert!(stop_signals(&sim).is_empty());
    }

    #[test]
    fn a_docker_runner_waits_out_the_stop_wait_before_it_is_stopped() {
        let sim = Rc::new(RefCell::new(Sim::default()));
        // A-1 idle: A-2 is not wanted and must wait out the whole wait.
        sim.borrow_mut().set("runner-A-1", true, false, true);
        sim.borrow_mut().set("runner-A-2", true, false, true);
        let hosts = [host("A", 2, Kind::Docker, None)];
        let order = stages::order(&hosts);
        let mut docker = sim_docker(sim.clone());
        let mut memory = Memory::default();
        let t0 = Instant::now();
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut docker,
            &mut memory,
            t0,
            WAIT,
        );
        assert_eq!(ours["runner-A-2"], State::Idle);
        assert!(stop_signals(&sim).is_empty());
        tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut docker,
            &mut memory,
            t0 + WAIT - Duration::from_secs(1),
            WAIT,
        );
        assert!(stop_signals(&sim).is_empty());
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut docker,
            &mut memory,
            t0 + WAIT,
            WAIT,
        );
        assert_eq!(ours["runner-A-2"], State::Stopped);
        let signals = stop_signals(&sim);
        assert!(signals.iter().any(|c| c.contains("pkill")), "{signals:?}");
        assert!(!sim.borrow().containers["runner-A-2"].0);
    }

    #[test]
    fn a_docker_runner_busy_during_the_wait_waits_again() {
        let sim = Rc::new(RefCell::new(Sim::default()));
        sim.borrow_mut().set("runner-A-1", true, false, true);
        sim.borrow_mut().set("runner-A-2", true, false, true);
        let hosts = [host("A", 2, Kind::Docker, None)];
        let order = stages::order(&hosts);
        let mut docker = sim_docker(sim.clone());
        let mut memory = Memory::default();
        let t0 = Instant::now();
        tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut docker,
            &mut memory,
            t0,
            WAIT,
        );
        // Halfway through the wait a job arrives, and finishes 40 s later.
        sim.borrow_mut().set("runner-A-2", true, true, true);
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut docker,
            &mut memory,
            t0 + Duration::from_secs(60),
            WAIT,
        );
        assert_eq!(ours["runner-A-2"], State::Busy);
        assert!(stop_signals(&sim).is_empty());
        sim.borrow_mut().set("runner-A-2", true, false, true);
        for secs in [100, 270] {
            let ours = tick(
                &hosts[0],
                &order,
                &mut HashMap::new(),
                &mut docker,
                &mut memory,
                t0 + Duration::from_secs(secs),
                WAIT,
            );
            assert_eq!(ours["runner-A-2"], State::Idle, "no stop after {secs}s");
        }
        assert!(stop_signals(&sim).is_empty());
        // The wait restarted at 100 s: only past 280 s does it stop.
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut docker,
            &mut memory,
            t0 + Duration::from_secs(281),
            WAIT,
        );
        assert_eq!(ours["runner-A-2"], State::Stopped);
    }

    /// A fake actions-runner: run.sh starts bin/Runner.Listener, which starts
    /// bin/Runner.Worker when the file `job` exists and exits on INT.
    fn fake_runner(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join(".runner"), "{}").unwrap();
        let scripts = [
            (
                "run.sh",
                "#!/bin/sh\nexec \"$(dirname \"$0\")/bin/Runner.Listener\"\n",
            ),
            (
                "bin/Runner.Listener",
                "#!/bin/sh\ntrap 'exit 0' INT\nwhile :; do\n  [ -f job ] && { rm job; \"$(dirname \"$0\")/Runner.Worker\" & }\n  sleep 0.1\ndone\n",
            ),
            ("bin/Runner.Worker", "#!/bin/sh\nsleep 30\n"),
        ];
        for (file, body) in scripts {
            let path = dir.join(file);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    }

    fn eventually(runners: &mut Native, name: &str, want: State) {
        for _ in 0..50 {
            if runners.state(name) == want {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("{name} never became {want:?}, is {:?}", runners.state(name));
    }

    #[test]
    fn native_runner_starts_reports_busy_and_stops_on_int() {
        let root = temp_root("lifecycle");
        let _ = std::fs::remove_dir_all(&root);
        let dir = fake_runner(&root, "runner-A-1");
        let mut runners = Native {
            root: std::fs::canonicalize(&root).unwrap(),
            sys: System::new(),
        };
        assert_eq!(runners.state("runner-B-1"), State::Down);
        assert_eq!(runners.state("runner-A-1"), State::Stopped);
        runners.start("runner-A-1").unwrap();
        eventually(&mut runners, "runner-A-1", State::Idle);
        std::fs::write(dir.join("job"), "").unwrap();
        eventually(&mut runners, "runner-A-1", State::Busy);
        // Clean up the worker so only the listener is left to stop.
        let _ = Command::new("pkill")
            .args(["-f", &dir.join("bin/Runner.Worker").to_string_lossy()])
            .status();
        eventually(&mut runners, "runner-A-1", State::Idle);
        runners.stop("runner-A-1").unwrap();
        eventually(&mut runners, "runner-A-1", State::Stopped);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_native_runner_that_took_a_job_between_the_read_and_the_signal_is_left_alone() {
        let root = temp_root("handoff");
        let _ = std::fs::remove_dir_all(&root);
        let dir = fake_runner(&root, "runner-A-1");
        let mut runners = Native {
            root: std::fs::canonicalize(&root).unwrap(),
            sys: System::new(),
        };
        runners.start("runner-A-1").unwrap();
        eventually(&mut runners, "runner-A-1", State::Idle); // the loop's read
        std::fs::write(dir.join("job"), "").unwrap(); // GitHub hands it a job
        eventually(&mut runners, "runner-A-1", State::Busy);
        // The late read just before the signal must find it busy.
        assert!(!runners.stop_if_idle("runner-A-1").unwrap());
        assert_eq!(runners.state("runner-A-1"), State::Busy);
        // With the job done, the stop does go through.
        let _ = Command::new("pkill")
            .args(["-f", &dir.join("bin/Runner.Worker").to_string_lossy()])
            .status();
        eventually(&mut runners, "runner-A-1", State::Idle);
        assert!(runners.stop_if_idle("runner-A-1").unwrap());
        eventually(&mut runners, "runner-A-1", State::Stopped);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_native_runner_that_cannot_be_read_is_left_alone() {
        let root = temp_root("unreadable");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut runners = Native {
            root: std::fs::canonicalize(&root).unwrap(),
            sys: System::new(),
        };
        // No run.sh, no .runner: the state cannot be read.
        assert_eq!(runners.state("runner-A-1"), State::Down);
        // No signal goes out, and no error is reported either.
        assert!(!runners.stop_if_idle("runner-A-1").unwrap());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_native_runner_waits_out_the_stop_wait_before_it_is_stopped() {
        let root = temp_root("native-wait");
        let _ = std::fs::remove_dir_all(&root);
        fake_runner(&root, "runner-A-1");
        fake_runner(&root, "runner-A-2");
        let mut runners = Native {
            root: std::fs::canonicalize(&root).unwrap(),
            sys: System::new(),
        };
        runners.start("runner-A-1").unwrap();
        runners.start("runner-A-2").unwrap();
        eventually(&mut runners, "runner-A-1", State::Idle);
        eventually(&mut runners, "runner-A-2", State::Idle);
        let hosts = [host("A", 2, Kind::Native, Some(root.clone()))];
        let order = stages::order(&hosts);
        let mut memory = Memory::default();
        let t0 = Instant::now();
        // A-1 idle: A-2 is not wanted, but must stay up through the wait.
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut runners,
            &mut memory,
            t0,
            WAIT,
        );
        assert_eq!(ours["runner-A-2"], State::Idle);
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut runners,
            &mut memory,
            t0 + WAIT - Duration::from_secs(1),
            WAIT,
        );
        assert_eq!(ours["runner-A-2"], State::Idle);
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut runners,
            &mut memory,
            t0 + WAIT,
            WAIT,
        );
        assert_eq!(ours["runner-A-2"], State::Stopped);
        eventually(&mut runners, "runner-A-2", State::Stopped);
        // Clean up the runner we left running.
        let _ = Command::new("pkill")
            .args(["-f", &root.to_string_lossy()])
            .status();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_native_runner_busy_during_the_wait_waits_again() {
        let root = temp_root("native-busy");
        let _ = std::fs::remove_dir_all(&root);
        fake_runner(&root, "runner-A-1");
        let dir2 = fake_runner(&root, "runner-A-2");
        let mut runners = Native {
            root: std::fs::canonicalize(&root).unwrap(),
            sys: System::new(),
        };
        runners.start("runner-A-1").unwrap();
        runners.start("runner-A-2").unwrap();
        eventually(&mut runners, "runner-A-1", State::Idle);
        eventually(&mut runners, "runner-A-2", State::Idle);
        let hosts = [host("A", 2, Kind::Native, Some(root.clone()))];
        let order = stages::order(&hosts);
        let mut memory = Memory::default();
        let t0 = Instant::now();
        tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut runners,
            &mut memory,
            t0,
            WAIT,
        );
        // Halfway through the wait a job reaches A-2.
        std::fs::write(dir2.join("job"), "").unwrap();
        eventually(&mut runners, "runner-A-2", State::Busy);
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut runners,
            &mut memory,
            t0 + Duration::from_secs(60),
            WAIT,
        );
        assert_eq!(ours["runner-A-2"], State::Busy);
        // The job ends.
        let _ = Command::new("pkill")
            .args(["-f", &dir2.join("bin/Runner.Worker").to_string_lossy()])
            .status();
        eventually(&mut runners, "runner-A-2", State::Idle);
        // The wait restarted here, at 100 s: not over before 280 s.
        for secs in [100, 270] {
            let ours = tick(
                &hosts[0],
                &order,
                &mut HashMap::new(),
                &mut runners,
                &mut memory,
                t0 + Duration::from_secs(secs),
                WAIT,
            );
            assert_eq!(ours["runner-A-2"], State::Idle, "no stop after {secs}s");
        }
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut runners,
            &mut memory,
            t0 + Duration::from_secs(281),
            WAIT,
        );
        assert_eq!(ours["runner-A-2"], State::Stopped);
        eventually(&mut runners, "runner-A-2", State::Stopped);
        let _ = Command::new("pkill")
            .args(["-f", &root.to_string_lossy()])
            .status();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_hung_command_is_cut_off() {
        let t = Instant::now();
        let err = output_within(Duration::from_millis(300), "sleep", &["10"]).unwrap_err();
        assert!(err.contains("no answer"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(3));
        assert_eq!(output("echo", &["hi"]).unwrap(), "hi\n");
        assert!(output("false", &[]).is_err());
    }
}
