//! The loop on each host: read the states of the runners before ours, start or
//! stop ours, and serve our states to the hosts after us.

use crate::config::{Config, Host, runner_name};
use crate::local::Runners;
use crate::stages::{self, Action, State};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A runner that stops this soon after a start is crash-looping.
const QUICK_EXIT: Duration = Duration::from_secs(60);
/// How long a crash-looping runner is held as down before the next try.
const HOLD: Duration = Duration::from_secs(300);

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Status {
    pub host: String,
    pub runners: BTreeMap<String, State>,
}

/// What the endpoint serves, and when the loop last brought it up to date.
pub struct Published {
    pub status: Status,
    pub at: Instant,
}

pub type Shared = Arc<Mutex<Published>>;

/// Per runner: when this agent last started it, until when it is held, and
/// since when it has been idle with nobody wanting it, in one go.
#[derive(Default)]
pub struct Memory {
    started: HashMap<String, Instant>,
    held: HashMap<String, Instant>,
    idle_since: HashMap<String, Instant>,
}

pub fn run(config: &Config, me: &Host, mut runners: Box<dyn Runners>) -> Result<(), String> {
    // Serve real states from the first answer: an empty list reads as all down.
    let first = (1..=me.runners)
        .map(|n| runner_name(&me.name, n))
        .map(|r| {
            let s = runners.state(&r);
            (r, s)
        })
        .collect();
    let shared: Shared = Arc::new(Mutex::new(Published {
        status: Status {
            host: me.name.clone(),
            runners: first,
        },
        at: Instant::now(),
    }));
    let listen = config.listen(me);
    let server =
        tiny_http::Server::http(listen).map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    eprintln!("{}: serving status on {listen}", me.name);
    let poll = Duration::from_secs(config.poll);
    let stop_after_idle = Duration::from_secs(config.stop_after_idle_secs);
    // Older than this, the loop is stuck and the states may be wrong.
    let stale = poll * 3 + Duration::from_secs(60);
    let server = {
        let shared = shared.clone();
        std::thread::spawn(move || serve(server, shared, stale))
    };
    let order = stages::order(&config.hosts);
    let mut errors = HashMap::new();
    let mut memory = Memory::default();
    loop {
        if server.is_finished() {
            // tiny_http stops accepting after one accept error; let the
            // service manager restart us rather than go silent.
            return Err("the status endpoint stopped".into());
        }
        let mut states = fetch_before(config, me, &order, &mut errors);
        let ours = tick(
            me,
            &order,
            &mut states,
            runners.as_mut(),
            &mut memory,
            Instant::now(),
            stop_after_idle,
        );
        let mut p = shared.lock().unwrap_or_else(|e| e.into_inner());
        p.status.runners = ours;
        p.at = Instant::now();
        drop(p);
        std::thread::sleep(poll);
    }
}

/// One pass over this host's runners, in order, so that starting runner-X-1
/// is seen when deciding about runner-X-2 in the same pass. An unwanted idle
/// runner is stopped only once it has been idle and unwanted for
/// `stop_after_idle` in one go, counted from its start too, and its state is
/// read once more just before the signal. Returns their states.
pub fn tick(
    me: &Host,
    order: &[String],
    states: &mut HashMap<String, State>,
    runners: &mut dyn Runners,
    memory: &mut Memory,
    now: Instant,
    stop_after_idle: Duration,
) -> BTreeMap<String, State> {
    let mut ours = BTreeMap::new();
    for n in 1..=me.runners {
        let r = runner_name(&me.name, n);
        let mut state = runners.state(&r);
        if state == State::Stopped {
            let quick = memory
                .started
                .remove(&r)
                .is_some_and(|t| now.duration_since(t) < QUICK_EXIT);
            if quick {
                eprintln!("{r}: stopped soon after it was started; holding it as down");
                memory.held.insert(r.clone(), now + HOLD);
            }
            if memory.held.get(&r).is_some_and(|until| now < *until) {
                state = State::Down;
            }
        } else {
            memory.held.remove(&r);
        }
        let wanted = stages::wanted(order, states, &r);
        // The stop wait runs only while the runner is idle and nobody wants
        // it; any check that finds otherwise starts the wait again.
        if state == State::Idle && !wanted {
            memory.idle_since.entry(r.clone()).or_insert(now);
        } else {
            memory.idle_since.remove(&r);
        }
        let result = match stages::action(wanted, state) {
            Action::Start => runners.start(&r).map(|()| {
                memory.started.insert(r.clone(), now);
                // A runner started now is idle from now on, so the wait is
                // counted from its start too: one that comes up unwanted is
                // not stopped seconds later with a job on its way.
                memory.idle_since.insert(r.clone(), now);
                state = State::Idle;
                "started"
            }),
            // A job can reach a runner the moment it comes up: hold the stop
            // until the whole wait has passed, then read the state once more
            // just before the signal.
            Action::Stop => {
                let since = memory.idle_since.get(&r).copied().unwrap_or(now);
                if now.duration_since(since) < stop_after_idle {
                    Ok("")
                } else {
                    memory.idle_since.remove(&r);
                    runners.stop_if_idle(&r).map(|stopped| {
                        if stopped {
                            memory.started.remove(&r);
                            state = State::Stopped;
                            "stopped"
                        } else {
                            ""
                        }
                    })
                }
            }
            Action::Leave => Ok(""),
        };
        match result {
            Ok("") => {}
            Ok(done) => eprintln!("{r}: {done}"),
            Err(e) => {
                eprintln!("{r}: {e}");
                state = State::Down;
            }
        }
        states.insert(r.clone(), state);
        ours.insert(r, state);
    }
    ours
}

/// The states of the runners on hosts that have one before our last runner.
/// A host that does not answer leaves its runners out, and so counts as down.
/// `errors` holds each host's last error, so a lasting one is logged once.
fn fetch_before(
    config: &Config,
    me: &Host,
    order: &[String],
    errors: &mut HashMap<String, String>,
) -> HashMap<String, State> {
    let last = runner_name(&me.name, me.runners);
    let earlier = &order[..order.iter().position(|r| *r == last).unwrap_or(0)];
    let mut states = HashMap::new();
    for h in &config.hosts {
        let prefix = format!("runner-{}-", h.name);
        if h.name == me.name || !earlier.iter().any(|r| r.starts_with(&prefix)) {
            continue;
        }
        let error = match fetch(&h.endpoint) {
            Ok(status) if status.host == h.name => {
                states.extend(own_runners(h, status));
                None
            }
            Ok(status) => Some(format!("answers as host {}", status.host)),
            Err(e) => Some(e),
        };
        match (error, errors.get(&h.name)) {
            (Some(e), Some(last)) if *last == e => {}
            (Some(e), _) => {
                eprintln!("{}: {e}", h.endpoint);
                errors.insert(h.name.clone(), e);
            }
            (None, Some(_)) => {
                eprintln!("{}: answers again", h.endpoint);
                errors.remove(&h.name);
            }
            (None, None) => {}
        }
    }
    states
}

/// Only the runners the fleet file gives that host: a peer cannot speak for others.
fn own_runners(h: &Host, status: Status) -> impl Iterator<Item = (String, State)> + '_ {
    status
        .runners
        .into_iter()
        .filter(|(r, _)| (1..=h.runners).any(|n| *r == runner_name(&h.name, n)))
}

pub fn fetch(endpoint: &str) -> Result<Status, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(3)))
        .build()
        .into();
    let body = agent
        .get(format!("{}/status", endpoint.trim_end_matches('/')))
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string()
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&body).map_err(|e| e.to_string())
}

fn serve(server: tiny_http::Server, shared: Shared, stale: Duration) {
    for request in server.incoming_requests() {
        let response = if request.url() != "/status" {
            tiny_http::Response::from_string("not found").with_status_code(404)
        } else {
            let p = shared.lock().unwrap_or_else(|e| e.into_inner());
            if p.at.elapsed() > stale {
                tiny_http::Response::from_string("the loop is stuck").with_status_code(503)
            } else {
                let body = serde_json::to_string(&p.status).unwrap_or_default();
                tiny_http::Response::from_string(body).with_header(tiny_http::Header {
                    field: "Content-Type".parse().expect("valid header name"),
                    value: "application/json".parse().expect("valid header value"),
                })
            }
        };
        let _ = request.respond(response);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Kind;

    /// The default stop wait, as in the fleet file.
    const WAIT_SECS: u64 = 180;
    const WAIT: Duration = Duration::from_secs(WAIT_SECS);

    struct Fake(HashMap<String, State>, Vec<String>);

    impl Runners for Fake {
        fn state(&mut self, r: &str) -> State {
            self.0.get(r).copied().unwrap_or(State::Down)
        }
        fn start(&mut self, r: &str) -> Result<(), String> {
            self.1.push(format!("start {r}"));
            self.0.insert(r.to_string(), State::Idle);
            Ok(())
        }
        fn stop(&mut self, r: &str) -> Result<(), String> {
            self.1.push(format!("stop {r}"));
            self.0.insert(r.to_string(), State::Stopped);
            Ok(())
        }
    }

    fn fake(list: &[(&str, State)]) -> Fake {
        Fake(
            list.iter().map(|(r, s)| (r.to_string(), *s)).collect(),
            vec![],
        )
    }

    /// The states of another host's runners, as the loop would fetch them.
    fn before(runner: &str, state: State) -> HashMap<String, State> {
        HashMap::from([(runner.to_string(), state)])
    }

    fn host(name: &str, runners: u32) -> Host {
        Host {
            name: name.into(),
            endpoint: "http://127.0.0.1:1".into(),
            runners,
            listen: None,
            kind: Kind::Docker,
            root: None,
        }
    }

    fn published(at: Instant) -> Shared {
        Arc::new(Mutex::new(Published {
            status: Status {
                host: "B".into(),
                runners: BTreeMap::from([("runner-B-1".into(), State::Busy)]),
            },
            at,
        }))
    }

    #[test]
    fn spills_over_to_our_second_runner_only_when_the_first_is_busy() {
        let hosts = [host("A", 2), host("B", 2)];
        let order = stages::order(&hosts);
        let mut f = fake(&[("runner-B-1", State::Stopped), ("runner-B-2", State::Idle)]);
        // A-1 busy: B-1 starts. It is idle now, so B-2 is not wanted: it
        // waits out the whole stop wait before it is stopped.
        let mut memory = Memory::default();
        let t0 = Instant::now();
        let ours = tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Busy),
            &mut f,
            &mut memory,
            t0,
            WAIT,
        );
        assert_eq!(f.1, ["start runner-B-1"]);
        assert_eq!(ours["runner-B-1"], State::Idle);
        assert_eq!(ours["runner-B-2"], State::Idle);
        let ours = tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Busy),
            &mut f,
            &mut memory,
            t0 + WAIT,
            WAIT,
        );
        assert_eq!(f.1, ["start runner-B-1", "stop runner-B-2"]);
        assert_eq!(ours["runner-B-1"], State::Idle);
        assert_eq!(ours["runner-B-2"], State::Stopped);
    }

    #[test]
    fn a_runner_that_fails_to_start_counts_as_down() {
        struct Broken;
        impl Runners for Broken {
            fn state(&mut self, _: &str) -> State {
                State::Stopped
            }
            fn start(&mut self, _: &str) -> Result<(), String> {
                Err("no such container".into())
            }
            fn stop(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
        }
        let hosts = [host("B", 1)];
        let mut states = HashMap::new();
        let ours = tick(
            &hosts[0],
            &stages::order(&hosts),
            &mut states,
            &mut Broken,
            &mut Memory::default(),
            Instant::now(),
            WAIT,
        );
        assert_eq!(ours["runner-B-1"], State::Down);
    }

    #[test]
    fn a_runner_that_exits_right_after_start_is_held_down_so_the_next_one_runs() {
        let hosts = [host("A", 2)];
        let order = stages::order(&hosts);
        let mut f = fake(&[
            ("runner-A-1", State::Stopped),
            ("runner-A-2", State::Stopped),
        ]);
        let mut memory = Memory::default();
        let t0 = Instant::now();
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut f,
            &mut memory,
            t0,
            WAIT,
        );
        assert_eq!(ours["runner-A-1"], State::Idle);
        assert_eq!(f.1, ["start runner-A-1"]);
        // Ten seconds later it has exited again.
        f.0.insert("runner-A-1".into(), State::Stopped);
        let t1 = t0 + Duration::from_secs(10);
        let ours = tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut f,
            &mut memory,
            t1,
            WAIT,
        );
        assert_eq!(ours["runner-A-1"], State::Down);
        assert_eq!(f.1, ["start runner-A-1", "start runner-A-2"]);
        // During the hold A-2 covers for A-1: it is wanted, so the idle
        // seed from its start is dropped and the wait restarts later.
        tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut f,
            &mut memory,
            t1 + HOLD / 2,
            WAIT,
        );
        // After the hold it is tried again.
        let t2 = t1 + HOLD + Duration::from_secs(1);
        f.1.clear();
        f.0.insert("runner-A-2".into(), State::Idle);
        tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut f,
            &mut memory,
            t2,
            WAIT,
        );
        assert_eq!(f.1, ["start runner-A-1"]);
        // A-2 was found unwanted at t2 and waits out the whole stop wait.
        tick(
            &hosts[0],
            &order,
            &mut HashMap::new(),
            &mut f,
            &mut memory,
            t2 + WAIT,
            WAIT,
        );
        assert_eq!(f.1, ["start runner-A-1", "stop runner-A-2"]);
    }

    #[test]
    fn does_not_stop_a_runner_that_took_a_job_since_the_first_look() {
        // Idle for the loop's own read, in both passes; busy for the late
        // read the stop makes just before it would send the signal.
        struct Racy(u32, Vec<String>);
        impl Runners for Racy {
            fn state(&mut self, _: &str) -> State {
                self.0 += 1;
                if self.0 <= 2 {
                    State::Idle
                } else {
                    State::Busy
                }
            }
            fn start(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn stop(&mut self, r: &str) -> Result<(), String> {
                self.1.push(r.into());
                Ok(())
            }
        }
        let hosts = [host("A", 1), host("B", 1)];
        let mut racy = Racy(0, vec![]);
        let mut memory = Memory::default();
        let t0 = Instant::now();
        let ours = tick(
            &hosts[1],
            &stages::order(&hosts),
            &mut before("runner-A-1", State::Idle),
            &mut racy,
            &mut memory,
            t0,
            WAIT,
        );
        assert!(racy.1.is_empty());
        assert_eq!(ours["runner-B-1"], State::Idle);
        // The wait is over; the stop reads once more and finds the job.
        let ours = tick(
            &hosts[1],
            &stages::order(&hosts),
            &mut before("runner-A-1", State::Idle),
            &mut racy,
            &mut memory,
            t0 + WAIT,
            WAIT,
        );
        assert!(racy.1.is_empty());
        assert_eq!(ours["runner-B-1"], State::Idle);
    }

    #[test]
    fn an_unwanted_idle_runner_is_stopped_only_after_the_whole_wait() {
        // A-1 idle: B-1 is not wanted from the first check on.
        let hosts = [host("A", 1), host("B", 1)];
        let order = stages::order(&hosts);
        let mut f = fake(&[("runner-B-1", State::Idle)]);
        let mut memory = Memory::default();
        let t0 = Instant::now();
        for secs in [0, 1, WAIT_SECS - 1] {
            let ours = tick(
                &hosts[1],
                &order,
                &mut before("runner-A-1", State::Idle),
                &mut f,
                &mut memory,
                t0 + Duration::from_secs(secs),
                WAIT,
            );
            assert_eq!(ours["runner-B-1"], State::Idle, "no stop after {secs}s");
            assert_eq!(f.1, Vec::<String>::new(), "no stop after {secs}s");
        }
        let ours = tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Idle),
            &mut f,
            &mut memory,
            t0 + WAIT,
            WAIT,
        );
        assert_eq!(f.1, ["stop runner-B-1"]);
        assert_eq!(ours["runner-B-1"], State::Stopped);
    }

    #[test]
    fn a_break_during_the_wait_starts_it_again() {
        let hosts = [host("A", 1), host("B", 1)];
        let order = stages::order(&hosts);
        let mut f = fake(&[("runner-B-1", State::Idle)]);
        let mut memory = Memory::default();
        let t0 = Instant::now();
        // The wait runs from t0 while A-1 sits idle.
        tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Idle),
            &mut f,
            &mut memory,
            t0,
            WAIT,
        );
        // Halfway through, A-1 takes a job: B-1 is wanted again, a break.
        tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Busy),
            &mut f,
            &mut memory,
            t0 + Duration::from_secs(100),
            WAIT,
        );
        // A-1 goes idle again: the wait restarts here, at 120 s.
        tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Idle),
            &mut f,
            &mut memory,
            t0 + Duration::from_secs(120),
            WAIT,
        );
        // Halfway through that, a job reaches B-1 itself: another break.
        f.0.insert("runner-B-1".to_string(), State::Busy);
        tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Idle),
            &mut f,
            &mut memory,
            t0 + Duration::from_secs(150),
            WAIT,
        );
        f.0.insert("runner-B-1".to_string(), State::Idle);
        tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Idle),
            &mut f,
            &mut memory,
            t0 + Duration::from_secs(160),
            WAIT,
        );
        assert_eq!(f.1, Vec::<String>::new());
        // 140 s into the restarted wait: not yet.
        tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Idle),
            &mut f,
            &mut memory,
            t0 + Duration::from_secs(300),
            WAIT,
        );
        assert_eq!(f.1, Vec::<String>::new());
        // 181 s into it: now the wait is whole.
        tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Idle),
            &mut f,
            &mut memory,
            t0 + Duration::from_secs(341),
            WAIT,
        );
        assert_eq!(f.1, ["stop runner-B-1"]);
    }

    #[test]
    fn the_wait_counts_from_the_start_of_a_runner_that_never_ran_a_job() {
        // B-1 starts wanted at t0 (A-1 is busy), so it is idle from its
        // start. When A-1 goes idle the wait is counted from t0, not from
        // the first check that found it unwanted.
        let hosts = [host("A", 1), host("B", 1)];
        let order = stages::order(&hosts);
        let mut f = fake(&[("runner-B-1", State::Stopped)]);
        let mut memory = Memory::default();
        let t0 = Instant::now();
        let ours = tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Busy),
            &mut f,
            &mut memory,
            t0,
            WAIT,
        );
        assert_eq!(ours["runner-B-1"], State::Idle);
        // 10 s in, A-1 goes idle: B-1 is unwanted but has been idle since t0.
        for secs in [10, WAIT_SECS - 1] {
            let ours = tick(
                &hosts[1],
                &order,
                &mut before("runner-A-1", State::Idle),
                &mut f,
                &mut memory,
                t0 + Duration::from_secs(secs),
                WAIT,
            );
            assert_eq!(ours["runner-B-1"], State::Idle, "no stop after {secs}s");
        }
        assert_eq!(f.1, ["start runner-B-1"]);
        // Whole, counted from the start: it stops at t0 + 180 s.
        tick(
            &hosts[1],
            &order,
            &mut before("runner-A-1", State::Idle),
            &mut f,
            &mut memory,
            t0 + WAIT,
            WAIT,
        );
        assert_eq!(f.1, ["start runner-B-1", "stop runner-B-1"]);
    }

    #[test]
    fn a_peer_speaks_only_for_its_own_runners() {
        let status = Status {
            host: "A".into(),
            runners: BTreeMap::from([
                ("runner-A-1".into(), State::Busy),
                ("runner-A-9".into(), State::Busy),
                ("runner-B-1".into(), State::Busy),
            ]),
        };
        let got: Vec<_> = own_runners(&host("A", 2), status).collect();
        assert_eq!(got, [("runner-A-1".to_string(), State::Busy)]);
    }

    fn served(shared: Shared, stale: Duration) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        std::thread::spawn(move || serve(server, shared, stale));
        format!("http://{addr}")
    }

    #[test]
    fn serves_its_status_and_reads_another() {
        let url = served(published(Instant::now()), Duration::from_secs(60));
        let got = fetch(&url).unwrap();
        assert_eq!(got.runners["runner-B-1"], State::Busy);
        assert!(fetch("http://127.0.0.1:1").is_err());
    }

    #[test]
    fn a_stuck_loop_answers_503() {
        let old = Instant::now() - Duration::from_secs(120);
        let url = served(published(old), Duration::from_secs(60));
        assert!(fetch(&url).unwrap_err().contains("503"));
    }
}
