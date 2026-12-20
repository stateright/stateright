//! Explore a model's states and transitions.
//!
//! - [`Model::explore`] and [`serve`] support manual exploration.
//! - [`serve_with_spec`] also evaluates state predicates as you browse.
//! - [`serve_with_check`] lets you follow discoveries during a check
//!   and revisit them afterward.
//!
//! The following model methods customize Explorer's display:
//!
//! - [`Model::format_action`] labels each available action.
//! - [`Model::format_step`] describes the outcome of taking an action.
//! - [`Model::as_svg`] draws the selected path, for example as a sequence diagram.
//!
//! See [`serve`] for a complete example and the HTTP API.

use crate::{
    Expectation, Model, Path, ProgressReporter, ProgressWaker, Property, Report, SpecificationFor,
    Status, Verdict,
};
use serde_json::{Value, json};
use std::any::type_name;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::fs;
use std::io;
use std::net::ToSocketAddrs;
use std::ops::ControlFlow;
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::Duration;
use tiny_http::{Method, Request, Response, ResponseBox, Server, StatusCode};

/// Serve Explorer on the calling thread. Explorer follows only the
/// requested paths without starting a search or evaluating properties.
///
/// # Example
///
/// [`Model::explore`] calls this function with the model as its second argument.
///
/// ```no_run
/// use stateright::Model;
///
/// #[derive(Debug, Clone, PartialEq, Eq)]
/// enum FizzBuzzAction { Fizz, Buzz, FizzBuzz }
/// #[derive(Clone)]
/// struct FizzBuzzModel { max: usize }
///
/// impl Model for FizzBuzzModel {
///     type State = Vec<(usize, Option<FizzBuzzAction>)>;
///     type Action = Option<FizzBuzzAction>;
///     fn init_states(&self) -> Vec<Self::State> {
///         vec![Vec::new()]
///     }
///     fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
///         actions.push(
///             if state.len() % 15 == 0 {
///                 Some(FizzBuzzAction::FizzBuzz)
///             } else if state.len() % 5 == 0 {
///                 Some(FizzBuzzAction::Buzz)
///             } else if state.len() % 3 == 0 {
///                 Some(FizzBuzzAction::Fizz)
///             } else {
///                 None
///             });
///     }
///     fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
///         let mut state = state.clone();
///         state.push((state.len(), action));
///         Some(state)
///     }
///     fn within_boundary(&self, state: &Self::State) -> bool {
///         state.len() <= self.max
///     }
/// }
///
/// FizzBuzzModel { max: 30 }.explore("localhost:3000")?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # API
///
/// - `GET /` returns the Explorer UI as HTML.
/// - `GET /.status` returns the model type name. During and after a check it
///   also returns the search status, counts, verdicts, and discovery paths.
/// - `GET /.states` returns available initial states and their indices.
/// - `GET /.states/{init_state_index}/{action_index1}/{action_index2}/...` follows the specified
///   path and returns each available action, its index, and the resulting state, if any.
/// - `GET /.states/.../{invalid-index}` returns 404.
///
/// # Panics
///
/// Panics in the model propagate to the caller.
pub fn serve<M>(address: impl ToSocketAddrs, model: &M) -> io::Result<()>
where
    M: Model,
    M::Action: Debug + Clone + PartialEq,
    M::State: Debug + Clone + PartialEq,
{
    View::Browse(model, &[]).serve(&bind(address)?)
}

/// Evaluate properties as you browse without starting a search.
///
/// A single state can violate an invariant or satisfy a `sometimes`
/// property. In either case, Explorer shows the verdict for that state.
/// Otherwise it shows `Unknown`. For example, an invariant that holds in
/// the selected state might still fail in another reachable state.
///
/// Explorer shows states beyond [`Model::within_boundary`] for debugging. Once a
/// path leaves the boundary, Explorer stops evaluating properties along that path.
///
/// ```no_run
/// use stateright::{explorer, Property, Specification};
/// # let model = ();
/// # let is_ready = |_: &()| true;
/// let properties = [Property::sometimes("ready", &is_ready)];
/// explorer::serve_with_spec("localhost:3000", &model, &Specification::new(&properties))?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Panics
///
/// Panics in the model and property predicates propagate to the caller.
pub fn serve_with_spec<M: Model>(
    address: impl ToSocketAddrs,
    model: &M,
    spec: &SpecificationFor<'_, '_, M>,
) -> io::Result<()>
where
    M::Action: Debug + Clone + PartialEq,
    M::State: Debug + Clone + PartialEq,
{
    View::Browse(model, spec.properties).serve(&bind(address)?)
}

/// Follow discoveries in Explorer while a check is running.
///
/// Open an example or counterexample to step through the actions that
/// led to it. You can try other actions along the way without affecting
/// the search. Explorer keeps the final report and its discoveries
/// available after the check finishes.
///
/// The check's verdicts cover the search as a whole. As in [`serve_with_spec`],
/// the verdicts for the selected state depend on that state alone and
/// appear only if the path stays within the model boundary.
///
/// Pass the reporter to `check_with_reporter` to see live results.
///
/// ```no_run
/// use stateright::{explorer, DfsChecker, Specification};
/// # let model = ();
/// # let spec = Specification::new(&[]);
/// explorer::serve_with_check("localhost:3000", |reporter| {
///     DfsChecker::parallel().check_with_reporter(&model, &spec, reporter)
/// })?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Serving requests
///
/// Explorer binds the address before starting the check. Incoming requests
/// wake the reporting thread, which answers them using the current report.
/// While that thread renders a page or writes a response to a slow client,
/// search workers can continue, but other requests and the final report
/// have to wait. If the server fails during the check, Explorer requests
/// cancellation and returns the error after the workers stop.
///
/// # Panics
///
/// Panics in the check or while browsing the model propagate to the caller.
pub fn serve_with_check<'m, M: Model + 'm>(
    address: impl ToSocketAddrs,
    check: impl FnOnce(&mut dyn ProgressReporter<M>) -> Report<'m, M>,
) -> io::Result<()>
where
    M::Action: Debug + Clone + PartialEq,
    M::State: Debug + Clone + PartialEq,
{
    serve_check(&bind(address)?, check)
}

fn serve_check<'m, M: Model + 'm>(
    server: &Server,
    check: impl FnOnce(&mut dyn ProgressReporter<M>) -> Report<'m, M>,
) -> io::Result<()>
where
    M::Action: Debug + Clone + PartialEq,
    M::State: Debug + Clone + PartialEq,
{
    let waker = OnceLock::<ProgressWaker>::new();
    thread::scope(|scope| {
        // Drop the receiver before unblocking the listener so it can also
        // exit if it was waiting for room in a full queue.
        let _guard = ServerGuard(server);
        let (tx, requests) = mpsc::sync_channel(REQUESTS_PER_UPDATE);
        let wake = &waker;
        scope.spawn(move || {
            loop {
                let request = server.recv();
                let failed = request.is_err();
                if tx.send(request).is_err() {
                    break;
                }
                // If we woke the reporter first, it could find an empty queue
                // and miss this request. The first callback or final report
                // handles requests queued before the waker is registered.
                if let Some(waker) = wake.get() {
                    waker.wake();
                }
                if failed {
                    break;
                }
            }
        });
        let mut browser = Browser {
            requests: &requests,
            waker: &waker,
            error: None,
        };
        let report = check(&mut browser);
        if let Some(error) = browser.error {
            return Err(error);
        }
        let view = View::Check(&report);
        for request in requests {
            view.answer(request?);
        }
        Err(io::Error::other("Explorer listener stopped"))
    })
}

fn bind(address: impl ToSocketAddrs) -> io::Result<Server> {
    Server::http(address).map_err(io::Error::other)
}

struct ServerGuard<'s>(&'s Server);
impl Drop for ServerGuard<'_> {
    fn drop(&mut self) {
        self.0.unblock();
    }
}

// Allow a page load (assets, status, and states) in one update without
// letting a busy request queue keep the checker from joining workers.
const REQUESTS_PER_UPDATE: usize = 8;

struct Browser<'s> {
    requests: &'s mpsc::Receiver<io::Result<Request>>,
    waker: &'s OnceLock<ProgressWaker>,
    error: Option<io::Error>,
}

impl<M: Model> ProgressReporter<M> for Browser<'_>
where
    M::Action: Debug + Clone + PartialEq,
    M::State: Debug + Clone + PartialEq,
{
    fn set_waker(&mut self, waker: ProgressWaker) {
        self.waker.set(waker).expect("Explorer runs a single check");
    }

    fn interval(&self) -> Option<Duration> {
        None
    }

    fn progress(&mut self, report: &Report<'_, M>) -> ControlFlow<()> {
        for _ in 0..REQUESTS_PER_UPDATE {
            match self.requests.try_recv() {
                Ok(Ok(request)) => View::Check(report).answer(request),
                Err(mpsc::TryRecvError::Empty) => return ControlFlow::Continue(()),
                Ok(Err(error)) => {
                    self.error = Some(error);
                    return ControlFlow::Break(());
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = Some(io::Error::other("Explorer listener stopped"));
                    return ControlFlow::Break(());
                }
            }
        }
        // Several requests can share a single wake. Schedule another update
        // if we used the whole batch before observing an empty queue.
        if let Some(waker) = self.waker.get() {
            waker.wake();
        }
        ControlFlow::Continue(())
    }
}

enum View<'m, M: Model> {
    Browse(&'m M, &'m [Property<'m, M::State>]),
    Check(&'m Report<'m, M>),
}

impl<M: Model> View<'_, M>
where
    M::Action: Debug + Clone + PartialEq,
    M::State: Debug + Clone + PartialEq,
{
    fn serve(&self, server: &Server) -> io::Result<()> {
        loop {
            self.answer(server.recv()?);
        }
    }

    fn answer(&self, request: Request) {
        let response = self.respond(request.method(), request.url());
        if let Err(err) = request.respond(response) {
            log::warn!("Failed to send Explorer response: {err}");
        }
    }

    fn status(&self) -> Value {
        let mut view = json!({"model": type_name::<M>()});
        if let Self::Check(report) = self {
            let properties: Vec<_> = report
                .specification()
                .properties
                .iter()
                .map(|p| {
                    let path = report.discoveries().get(p.name);
                    json!({
                        "name": p.name,
                        "verdict": format!("{:?}", report.verdict(p.name)),
                        "path": path.map(|path| path.encode(report.model())),
                        "loopStart": path.and_then(Path::loop_start),
                    })
                })
                .collect();
            view["check"] = json!({
                "status": format!("{:?}", report.status()),
                "running": report.status() == Status::Running,
                "states": report.state_count(),
                "unique": report.checks_reachability().then(|| report.unique_state_count()),
                "depth": report.max_depth(),
                "properties": properties,
            });
        }
        view
    }

    fn respond(&self, method: &Method, url: &str) -> ResponseBox {
        macro_rules! get_ui_file {
            ($filename:literal) => {{
                let data = if let Ok(content) = fs::read(concat!("./ui/", $filename)) {
                    log::info!("Explorer dev mode. Loading {} from disk.", $filename);
                    content
                } else {
                    log::info!("Explorer release mode. Loading embedded {}.", $filename);
                    include_bytes!(concat!("../ui/", $filename)).to_vec()
                };
                Response::from_data(data).boxed()
            }};
        }

        match (method, url) {
            (Method::Get, "/") => get_ui_file!("index.htm"),
            (Method::Get, "/app.css") => get_ui_file!("app.css"),
            (Method::Get, "/app.js") => get_ui_file!("app.js"),
            (Method::Get, "/knockout-3.5.0.js") => get_ui_file!("knockout-3.5.0.js"),
            (Method::Get, "/.status") => {
                Response::from_data(serde_json::to_vec(&self.status()).unwrap()).boxed()
            }
            (Method::Get, path) if path == "/.states" || path.starts_with("/.states/") => {
                let (model, properties) = match self {
                    Self::Browse(model, properties) => (*model, *properties),
                    Self::Check(report) => (report.model(), report.specification().properties),
                };
                match states(model, &path["/.states".len()..], properties) {
                    Ok(states) => {
                        let views: Vec<_> = states.into_iter().map(StateView::json).collect();
                        Response::from_data(serde_json::to_vec(&views).unwrap()).boxed()
                    }
                    Err(err) => Response::from_string(err)
                        .with_status_code(StatusCode(404))
                        .boxed(),
                }
            }
            _ => Response::empty(StatusCode(404)).boxed(),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct StateView<State> {
    action: Option<String>,
    outcome: Option<String>,
    state: Option<State>,
    svg: Option<String>,
    action_index: Option<usize>,
    properties: Vec<Value>,
}

impl<State: Debug> StateView<State> {
    fn json(self) -> Value {
        let mut view = json!({"actionIndex": self.action_index});
        if let Some(action) = self.action {
            view["action"] = Value::String(action);
        }
        if let Some(outcome) = self.outcome {
            view["outcome"] = Value::String(outcome);
        }
        if let Some(svg) = self.svg {
            view["svg"] = Value::String(svg);
        }
        if let Some(state) = self.state {
            view["state"] = Value::String(format!("{state:#?}"));
            if !self.properties.is_empty() {
                view["properties"] = Value::Array(self.properties);
            }
        }
        view
    }
}

fn local_verdicts<M: Model>(
    model: &M,
    state: &M::State,
    properties: &[Property<'_, M::State>],
) -> Vec<Value> {
    if properties.is_empty() || !model.within_boundary(state) {
        return Vec::new();
    }
    properties
        .iter()
        .map(|p| {
            let verdict = match p.expectation {
                Expectation::Always if !(p.condition)(state) => Verdict::Violated,
                Expectation::Sometimes if (p.condition)(state) => Verdict::Satisfied,
                _ => Verdict::Unknown,
            };
            json!({"name": p.name, "verdict": format!("{verdict:?}")})
        })
        .collect()
}

fn states<M>(
    model: &M,
    path: &str,
    properties: &[Property<'_, M::State>],
) -> Result<Vec<StateView<M::State>>, String>
where
    M: Model,
    M::Action: Debug + Clone + PartialEq,
    M::State: Debug + Clone + PartialEq,
{
    // extract action indices
    let mut indices_str = path.to_string();
    if indices_str.ends_with('/') {
        let relevant_len = indices_str.len() - 1;
        indices_str.truncate(relevant_len);
    }
    let indices: VecDeque<_> = indices_str
        .split('/')
        .filter_map(|idx| idx.parse::<usize>().ok())
        .collect();

    // ensure all but the first string (which is empty) were parsed
    if indices.len() + 1 != indices_str.split('/').count() {
        return Err(format!("Unable to parse action indices {indices_str}"));
    }

    // now build up all the subsequent `StateView`s
    let mut results = Vec::new();
    if indices.is_empty() {
        for (init_index, state) in model.init_states().iter().enumerate() {
            let svg = {
                let indices: VecDeque<_> = VecDeque::from(vec![init_index]);
                Path::try_from_indices(model, indices).and_then(|path| model.as_svg(path))
            };
            results.push(StateView {
                action: None,
                outcome: None,
                properties: local_verdicts(model, state, properties),
                state: Some(state.clone()),
                svg,
                action_index: Some(init_index),
            });
        }
    } else if let Some(path) = Path::try_from_indices(model, indices.clone()) {
        // A checker stops at the first excluded state. Beyond that point
        // we still show the path for debugging, but omit property verdicts
        // even if a later state is back in bounds.
        let last_state = path.last_state().clone();
        let properties = if !properties.is_empty()
            && path
                .into_vec()
                .iter()
                .any(|(s, _)| !model.within_boundary(s))
        {
            &[]
        } else {
            properties
        };
        let mut actions = Vec::new();
        model.actions(&last_state, &mut actions);
        for (action_index, action) in actions.into_iter().enumerate() {
            let outcome = model.format_step(&last_state, action.clone());
            let state = model.next_state(&last_state, action.clone());
            if let Some(state) = state {
                let svg = {
                    let mut indices = indices.clone();
                    indices.push_back(action_index);
                    Path::try_from_indices(model, indices).and_then(|path| model.as_svg(path))
                };
                results.push(StateView {
                    action: Some(model.format_action(&action)),
                    outcome,
                    properties: local_verdicts(model, &state, properties),
                    state: Some(state),
                    svg,
                    action_index: Some(action_index),
                });
            } else {
                // "Action ignored" case is still returned, as it may be useful for debugging.
                results.push(StateView {
                    action: Some(model.format_action(&action)),
                    outcome: None,
                    properties: vec![],
                    state: None,
                    svg: None,
                    action_index: Some(action_index),
                });
            }
        }
    } else {
        return Err(format!(
            "Unable to find state following action indices {indices_str}"
        ));
    }

    Ok(results)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::actor::{RandomChoices, Timers};
    use crate::test_util::Chain;
    use crate::test_util::binary_clock::*;
    use crate::{DfsChecker, Specification, StopReason};
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::sync::{Arc, Mutex};

    fn get(addr: SocketAddr, path: &str) -> Value {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.contains("200 OK"));
        serde_json::from_str(body).unwrap()
    }

    fn follow_discovery(addr: SocketAddr, property: &Value) -> Value {
        let path = property["path"].as_str().unwrap();
        let (prefix, index) = path.rsplit_once('/').unwrap();
        let index = index.parse::<usize>().unwrap();
        let choices = get(addr, &format!("/.states/{prefix}"));
        choices
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["actionIndex"] == index)
            .unwrap()
            .clone()
    }

    #[test]
    fn evaluates_always_and_sometimes_on_individual_states() {
        let limit = 3;
        let model = Chain { limit: &limit };
        let target = 1;
        let at_one = |s: &usize| *s == target;
        let properties = [
            Property::always("not one", &|s| *s != 1),
            Property::sometimes("one", &at_one),
            Property::eventually("later", &|_| panic!("temporal predicate evaluated")),
            Property::always_reachable("reachable", &at_one),
        ];
        let view = View::Browse(&model, &properties);
        let get = |path| {
            let response = view.respond(&Method::Get, path);
            serde_json::from_reader::<_, Value>(response.into_reader()).unwrap()
        };
        assert!(get("/.status").get("check").is_none());
        // At 0 the invariant holds and the goal is absent. Neither tells
        // us what happens in other reachable states.
        let roots = get("/.states");
        assert!(roots[0].get("fingerprint").is_none());
        assert!(
            roots[0]["properties"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p["verdict"] == "Unknown")
        );
        // State 1 violates "not one" and witnesses "one". Checking
        // "later" and "reachable" requires reasoning about paths.
        assert_eq!(
            get("/.states/0")[0]["properties"],
            json!([
                {"name":"not one", "verdict":"Violated"},
                {"name":"one", "verdict":"Satisfied"},
                {"name":"later", "verdict":"Unknown"},
                {"name":"reachable", "verdict":"Unknown"}
            ])
        );
    }

    #[test]
    fn omits_local_verdicts_after_leaving_the_model_boundary() {
        struct Detour;
        impl Model for Detour {
            type State = u8;
            type Action = u8;

            fn init_states(&self) -> Vec<u8> {
                vec![0]
            }

            fn actions(&self, state: &u8, actions: &mut Vec<u8>) {
                match *state {
                    0 => actions.extend([1, 2]),
                    1 => actions.push(2),
                    _ => {}
                }
            }

            fn next_state(&self, _: &u8, action: u8) -> Option<u8> {
                Some(action)
            }

            fn within_boundary(&self, state: &u8) -> bool {
                *state != 1
            }
        }

        let properties = [
            Property::sometimes("two", &|s| *s == 2),
            Property::always("below two", &|s| *s < 2),
        ];
        let report = Detour.check(&Specification::new(&properties));
        for view in [View::Browse(&Detour, &properties), View::Check(&report)] {
            let get = |path| {
                let response = view.respond(&Method::Get, path);
                serde_json::from_reader::<_, Value>(response.into_reader()).unwrap()
            };
            // The checker can reach 2 directly but prunes the detour at 1.
            let choices = get("/.states/0");
            assert!(choices[0].get("properties").is_none());
            assert_eq!(choices[1]["properties"][0]["verdict"], "Satisfied");
            assert_eq!(choices[1]["properties"][1]["verdict"], "Violated");
            let detour = get("/.states/0/0");
            assert_eq!(detour[0]["state"], "2");
            assert!(detour[0].get("properties").is_none());
        }
    }

    #[test]
    fn bind_failure_prevents_the_check_from_starting() {
        let server = bind("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        assert!(serve_with_check::<BinaryClock>(addr, |_| panic!("check started")).is_err());
    }

    #[test]
    #[should_panic(expected = "startup failed")]
    fn a_panic_during_check_startup_propagates_to_the_caller() {
        let _ = serve_with_check::<BinaryClock>("127.0.0.1:0", |_| panic!("startup failed"));
    }

    #[test]
    fn explorer_disables_periodic_progress_updates() {
        let (_tx, requests) = mpsc::channel();
        let browser = Browser {
            requests: &requests,
            waker: &OnceLock::new(),
            error: None,
        };
        assert_eq!(ProgressReporter::<BinaryClock>::interval(&browser), None);
    }

    #[test]
    fn explorer_handles_concurrent_clients_and_cancels_on_shutdown() {
        let server = bind("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let model = Chain { limit: &usize::MAX };
        thread::scope(|scope| {
            scope.spawn(|| {
                let _guard = ServerGuard(&server);
                thread::scope(|clients| {
                    for _ in 0..24 {
                        clients.spawn(|| {
                            assert_eq!(get(addr, "/.status")["check"]["status"], "Running");
                        });
                    }
                });
            });
            let result = serve_check(&server, |reporter| {
                let report = DfsChecker::default()
                    .timeout(Duration::from_secs(5))
                    .check_with_reporter(&model, &Specification::new(&[]), reporter);
                assert_eq!(report.status(), Status::Incomplete(StopReason::Cancelled));
                report
            });
            assert!(result.is_err());
        });
    }

    #[test]
    fn server_failure_cancels_checking_and_preserves_error() {
        let model = Chain { limit: &usize::MAX };
        let (tx, requests) = mpsc::channel();
        let kind = io::ErrorKind::ConnectionAborted;
        tx.send(Err(io::Error::new(kind, "server stopped")))
            .unwrap();
        let mut browser = Browser {
            requests: &requests,
            waker: &OnceLock::new(),
            error: None,
        };
        let report = DfsChecker::default()
            .timeout(Duration::from_secs(5))
            .check_with_reporter(
                &model,
                &Specification::new(&[]),
                &mut browser as &mut dyn ProgressReporter<_>,
            );
        assert_eq!(report.status(), Status::Incomplete(StopReason::Cancelled));
        let error = browser.error.unwrap();
        assert_eq!(error.kind(), kind);
        assert_eq!(error.to_string(), "server stopped");
    }

    #[test]
    fn check_without_progress_updates_still_serves_final_report() {
        let server = bind("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let model = Chain { limit: &0 };
        thread::scope(|scope| {
            scope.spawn(|| {
                let _guard = ServerGuard(&server);
                let status = get(addr, "/.status");
                assert_eq!(status["check"]["status"], "Exhaustive");
                assert_eq!(status["check"]["properties"][0]["verdict"], "Satisfied");
                assert_eq!(get(addr, "/.states")[0]["state"], "0");
            });
            let result = serve_check(&server, |reporter| {
                // A short check can call finish without ever calling progress.
                // Simulate that case so the test never depends on worker speed.
                let report = model.check(&Specification::new(&[Property::always("zero", &|s| {
                    *s == 0
                })]));
                reporter.finish(&report);
                report
            });
            assert!(result.is_err()); // ServerGuard unblocked the receive.
        });
    }

    #[test]
    fn can_follow_a_discovery_during_and_after_a_check() {
        let server = bind("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let limit = 3;
        let model = Chain { limit: &limit };
        // Keep the worker at state 2 until the browser has followed the discovery at 1.
        let (resume, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let in_range = |s: &usize| {
            if *s == 2 {
                wait.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            *s <= limit
        };
        let properties = [
            Property::sometimes("one", &|s| *s == 1),
            Property::always("in range", &in_range),
        ];
        let (finished, done) = mpsc::channel();
        thread::scope(|scope| {
            let server = &server;
            scope.spawn(move || {
                let _guard = ServerGuard(server);
                let check = loop {
                    let status = get(addr, "/.status");
                    let check = &status["check"];
                    assert_eq!(check["status"], "Running");
                    if !check["properties"][0]["path"].is_null() {
                        break check.clone();
                    }
                };
                let discovery = &check["properties"][0];
                assert_eq!(discovery["verdict"], "Satisfied");
                assert_eq!(check["properties"][1]["verdict"], "Unknown");
                assert_eq!(follow_discovery(addr, discovery)["state"], "1");
                resume.send(()).unwrap();
                done.recv_timeout(Duration::from_secs(5)).unwrap();

                let status = get(addr, "/.status");
                let check = &status["check"];
                assert_eq!(check["status"], "Exhaustive");
                assert_eq!(check["properties"][1]["verdict"], "Satisfied");
                assert_eq!(&check["properties"][0], discovery);
                assert_eq!(
                    follow_discovery(addr, &check["properties"][0])["state"],
                    "1"
                );
            });
            let result = serve_check(server, |reporter| {
                let report = DfsChecker::default().check_with_reporter(
                    &model,
                    &Specification::new(&properties),
                    reporter,
                );
                finished.send(()).unwrap();
                report
            });
            assert!(result.is_err()); // ServerGuard unblocked the receive.
        });
    }

    #[test]
    fn can_init() {
        assert_eq!(
            states(&BinaryClock, "/", &[]).unwrap(),
            vec![
                StateView {
                    properties: vec![],
                    action: None,
                    outcome: None,
                    state: Some(0),
                    svg: None,
                    action_index: Some(0),
                },
                StateView {
                    properties: vec![],
                    action: None,
                    outcome: None,
                    state: Some(1),
                    svg: None,
                    action_index: Some(1),
                },
            ]
        );
    }

    #[test]
    fn can_next() {
        assert_eq!(
            states(&BinaryClock, "/1/0", &[]).unwrap(),
            vec![StateView {
                properties: vec![],
                action: Some("GoHigh".to_string()),
                outcome: Some("1".to_string()),
                state: Some(1),
                svg: None,
                action_index: Some(0),
            },]
        );
    }

    #[test]
    fn err_for_invalid_index() {
        assert_eq!(
            states(&BinaryClock, "/one/two/three", &[]).unwrap_err(),
            "Unable to parse action indices /one/two/three"
        );
        assert_eq!(
            states(&BinaryClock, "/1/2/3", &[]).unwrap_err(),
            "Unable to find state following action indices /1/2/3"
        );
    }

    #[test]
    fn smoke_test_states() {
        use crate::actor::actor_test_util::ping_pong::{PingPongCfg, PingPongMsg::*};
        use crate::actor::{ActorModelState, Envelope, Id, LossyNetwork, Network};

        let model = PingPongCfg {
            max_nat: 2,
            maintains_history: true,
        }
        .into_model()
        .init_network(Network::new_unordered_nonduplicating([]))
        .lossy_network(LossyNetwork::Yes);
        assert_eq!(
            states(&model, "/", &[]).unwrap(),
            vec![
                StateView {
                    properties: vec![],
                    action: None,
                    outcome: None,
                    state: Some(ActorModelState {
                        actor_states: vec![Arc::new(0), Arc::new(0)],
                        history: (0, 1),
                        timers_set: vec![Timers::new(); 2],
                        random_choices: vec![RandomChoices::default(); 2],
                        crashed: vec![false; 2],
                        network: Network::new_unordered_nonduplicating([
                            Envelope { src: Id::from(0), dst: Id::from(1), msg: Ping(0) },
                        ]),
                        actor_storages: vec![None; 2],
                    }),
                    svg: Some("<svg version=\'1.1\' baseProfile=\'full\' width=\'500\' height=\'30\' viewbox=\'-20 -20 520 50\' xmlns=\'http://www.w3.org/2000/svg\'><defs><marker class=\'svg-event-shape\' id=\'arrow\' markerWidth=\'12\' markerHeight=\'10\' refX=\'12\' refY=\'5\' orient=\'auto\'><polygon points=\'0 0, 12 5, 0 10\' /></marker></defs><line x1=\'0\' y1=\'0\' x2=\'0\' y2=\'30\' class=\'svg-actor-timeline\' />\n<text x=\'0\' y=\'0\' class=\'svg-actor-label\'>0</text>\n<line x1=\'100\' y1=\'0\' x2=\'100\' y2=\'30\' class=\'svg-actor-timeline\' />\n<text x=\'100\' y=\'0\' class=\'svg-actor-label\'>1</text>\n</svg>\n".to_string()),
                    action_index: Some(0),
                },
            ]);
        let states = states(&model, "/0", &[]).unwrap();
        assert_eq!(states.len(), 2);
        assert_eq!(
            states[0],
            StateView {
                    properties: vec![],
                action: Some("Drop(Envelope { src: Id(0), dst: Id(1), msg: Ping(0) })".to_string()),
                outcome: Some("DROP: Envelope { src: Id(0), dst: Id(1), msg: Ping(0) }".to_string()),
                state: Some(ActorModelState {
                    actor_states: vec![Arc::new(0), Arc::new(0)],
                    history: (0, 1),
                    timers_set: vec![Timers::new(); 2],
                    random_choices: vec![RandomChoices::default(); 2],
                    crashed: vec![false; 2],
                    network: Network::new_unordered_nonduplicating([]),
                    actor_storages: vec![None; 2],
                }),
                svg: Some("<svg version='1.1' baseProfile='full' width='500' height='60' viewbox='-20 -20 520 80' xmlns='http://www.w3.org/2000/svg'><defs><marker class='svg-event-shape' id='arrow' markerWidth='12' markerHeight='10' refX='12' refY='5' orient='auto'><polygon points='0 0, 12 5, 0 10' /></marker></defs><line x1='0' y1='0' x2='0' y2='60' class='svg-actor-timeline' />\n<text x='0' y='0' class='svg-actor-label'>0</text>\n<line x1='100' y1='0' x2='100' y2='60' class='svg-actor-timeline' />\n<text x='100' y='0' class='svg-actor-label'>1</text>\n</svg>\n".to_string()),
                action_index: Some(0),
            });
        assert_eq!(
            states[1],
            StateView {
                    properties: vec![],
                action: Some("Id(0) → Ping(0) → Id(1)".to_string()),
                outcome: Some("OUT: [Send(Id(0), Pong(0))]\n\nNEXT_STATE: 1\n\nPREV_STATE: 0\n".to_string()),
                state: Some(ActorModelState {
                    actor_states: vec![
                        Arc::new(0),
                        Arc::new(1),
                    ],
                    history: (1, 2),
                    timers_set: vec![Timers::new(); 2],
                    random_choices: vec![RandomChoices::default(); 2],
                    crashed: vec![false; 2],
                    network: Network::new_unordered_nonduplicating([
                        Envelope { src: Id::from(1), dst: Id::from(0), msg: Pong(0) },
                    ]),
                    actor_storages: vec![None; 2],
                }),
                svg: Some("<svg version='1.1' baseProfile='full' width='500' height='60' viewbox='-20 -20 520 80' xmlns='http://www.w3.org/2000/svg'><defs><marker class='svg-event-shape' id='arrow' markerWidth='12' markerHeight='10' refX='12' refY='5' orient='auto'><polygon points='0 0, 12 5, 0 10' /></marker></defs><line x1='0' y1='0' x2='0' y2='60' class='svg-actor-timeline' />\n<text x='0' y='0' class='svg-actor-label'>0</text>\n<line x1='100' y1='0' x2='100' y2='60' class='svg-actor-timeline' />\n<text x='100' y='0' class='svg-actor-label'>1</text>\n<line x1='0' x2='100' y1='0' y2='30' marker-end='url(#arrow)' class='svg-event-line' />\n<text x='100' y='30' class='svg-event-label'>Ping(0)</text>\n</svg>\n".to_string()),
                action_index: Some(1),
            });
    }

    #[test]
    fn browsing_only_queries_actions_for_the_requested_state() {
        struct Counter {
            actions_queried: std::cell::Cell<bool>,
        }

        impl Model for Counter {
            type State = usize;
            type Action = ();

            fn init_states(&self) -> Vec<usize> {
                vec![0]
            }

            fn actions(&self, state: &usize, actions: &mut Vec<()>) {
                assert_eq!(*state, 0, "queried actions for an unrequested state");
                self.actions_queried.set(true);
                actions.push(());
            }

            fn next_state(&self, state: &usize, _: ()) -> Option<usize> {
                Some(state + 1)
            }
        }

        let model = Counter {
            actions_queried: std::cell::Cell::new(false),
        };
        for path in ["/.status", "/.states"] {
            assert_eq!(
                View::Browse(&model, &[])
                    .respond(&Method::Get, path)
                    .status_code(),
                StatusCode(200)
            );
            assert!(!model.actions_queried.get(), "GET {path}");
        }

        assert_eq!(
            View::Browse(&model, &[])
                .respond(&Method::Get, "/.states/0")
                .status_code(),
            StatusCode(200)
        );
        assert!(model.actions_queried.get());
    }

    #[test]
    fn run_to_completion_endpoint_is_unavailable() {
        assert_eq!(
            View::Browse(&BinaryClock, &[])
                .respond(&Method::Post, "/.runtocompletion")
                .status_code(),
            StatusCode(404)
        );
    }
}
