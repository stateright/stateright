//! Explore a model's states and transitions.
//!
//! [`Model::explore`] is a convenience method for [`serve`].
//! The following model methods customize Explorer's display:
//!
//! - [`Model::format_action`] labels each available action.
//! - [`Model::format_step`] describes the outcome of taking an action.
//! - [`Model::as_svg`] draws the selected path, for example as a sequence diagram.
//!
//! See [`serve`] for a complete example and the HTTP API.

use crate::{Model, Path, fingerprint};
use serde::ser::{SerializeStruct, Serializer};
use std::collections::VecDeque;
use std::fmt::Debug;
use std::hash::Hash;
use std::net::ToSocketAddrs;
use tiny_http::{Method, Response, ResponseBox, StatusCode};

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
/// #[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
/// - `GET /.status` returns the model type name.
/// - `GET /.states` returns available initial states and their indices.
/// - `GET /.states/{init_state_index}/{action_index1}/{action_index2}/...` follows the specified
///   path and returns each available action, its index, and the resulting state, if any.
/// - `GET /.states/.../{invalid-index}` returns 404.
pub fn serve<M>(address: impl ToSocketAddrs, model: &M) -> std::io::Result<()>
where
    M: Model,
    M::Action: Debug + Clone + PartialEq,
    M::State: Debug + Hash + Clone + PartialEq,
{
    let server = tiny_http::Server::http(address).map_err(std::io::Error::other)?;
    loop {
        let request = server.recv()?;
        let response = respond(model, request.method(), request.url());
        if let Err(err) = request.respond(response) {
            log::warn!("Failed to send Explorer response: {err}");
        }
    }
}

fn respond<M>(model: &M, method: &Method, url: &str) -> ResponseBox
where
    M: Model,
    M::Action: Debug + Clone + PartialEq,
    M::State: Debug + Hash + Clone + PartialEq,
{
    macro_rules! get_ui_file {
        ($filename:literal) => {{
            let data = if let Ok(content) = std::fs::read(concat!("./ui/", $filename)) {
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
        (Method::Get, "/.status") => Response::from_data(
            serde_json::to_vec(&serde_json::json!({"model": std::any::type_name::<M>()})).unwrap(),
        )
        .boxed(),
        (Method::Get, path) if path == "/.states" || path.starts_with("/.states/") => {
            match states(model, &path["/.states".len()..]) {
                Ok(states) => Response::from_data(serde_json::to_vec(&states).unwrap()).boxed(),
                Err(err) => Response::from_string(err)
                    .with_status_code(StatusCode(404))
                    .boxed(),
            }
        }
        _ => Response::empty(StatusCode(404)).boxed(),
    }
}

#[derive(Debug, Eq, PartialEq)]
struct StateView<State> {
    action: Option<String>,
    outcome: Option<String>,
    state: Option<State>,
    svg: Option<String>,
    action_index: Option<usize>,
}

impl<State> serde::Serialize for StateView<State>
where
    State: Debug + Hash,
{
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut field_cnt: usize = 0;
        if self.action.is_some() {
            field_cnt += 1;
        }
        if self.outcome.is_some() {
            field_cnt += 1;
        }
        if self.state.is_some() {
            field_cnt += 2; // state and its fingerprint
        }
        if self.svg.is_some() {
            field_cnt += 1;
        }
        if self.action_index.is_some() {
            field_cnt += 1;
        }
        let mut out = ser.serialize_struct("StateView", field_cnt)?;
        if let Some(ref action) = self.action {
            out.serialize_field("action", action)?;
        }
        if let Some(ref outcome) = self.outcome {
            out.serialize_field("outcome", outcome)?;
        }
        if let Some(ref state) = self.state {
            out.serialize_field("state", &format!("{state:#?}"))?;
            out.serialize_field("fingerprint", &format!("{:?}", fingerprint(&state)))?;
        }
        if let Some(ref svg) = self.svg {
            out.serialize_field("svg", svg)?;
        }
        if let Some(action_index) = self.action_index {
            // NOTE: key name should be identical to the front-end (app.js)
            out.serialize_field("actionIndex", &action_index)?;
        }
        out.end()
    }
}

fn states<M>(model: &M, path: &str) -> Result<Vec<StateView<M::State>>, String>
where
    M: Model,
    M::Action: Debug + Clone + PartialEq,
    M::State: Debug + Hash + Clone + PartialEq,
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
                model.as_svg(Path::from_action_indices::<M>(model, indices))
            };
            results.push(StateView {
                action: None,
                outcome: None,
                state: Some(state.clone()),
                svg,
                action_index: Some(init_index),
            });
        }
    } else if let Some(last_state) = Path::final_state::<M>(model, indices.clone()) {
        // Generate the actions three times because `next_state` and
        // `format_step` consume their actions.
        let mut actions1 = Vec::new();
        let mut actions2 = Vec::new();
        let mut actions3 = Vec::new();
        model.actions(&last_state, &mut actions1);
        model.actions(&last_state, &mut actions2);
        model.actions(&last_state, &mut actions3);
        for (action_index, ((action, action2), action3)) in
            actions1.into_iter().zip(actions2).zip(actions3).enumerate()
        {
            let outcome = model.format_step(&last_state, action2);
            let state = model.next_state(&last_state, action3);
            log::debug!(
                "explorer generated state transition: {} -> {}",
                fingerprint(&last_state),
                fingerprint(&state)
            );
            if let Some(state) = state {
                let svg = {
                    let mut indices: VecDeque<_> = indices.clone().into_iter().collect();
                    indices.push_back(action_index);
                    model.as_svg(Path::from_action_indices::<M>(model, indices))
                };
                results.push(StateView {
                    action: Some(model.format_action(&action)),
                    outcome,
                    state: Some(state),
                    svg,
                    action_index: Some(action_index),
                });
            } else {
                // "Action ignored" case is still returned, as it may be useful for debugging.
                results.push(StateView {
                    action: Some(model.format_action(&action)),
                    outcome: None,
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
    use crate::test_util::binary_clock::*;
    use std::sync::Arc;

    #[test]
    fn can_init() {
        assert_eq!(
            states(&BinaryClock, "/").unwrap(),
            vec![
                StateView {
                    action: None,
                    outcome: None,
                    state: Some(0),
                    svg: None,
                    action_index: Some(0),
                },
                StateView {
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
            states(&BinaryClock, "/1/0").unwrap(),
            vec![StateView {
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
            states(&BinaryClock, "/one/two/three").unwrap_err(),
            "Unable to parse action indices /one/two/three"
        );
        assert_eq!(
            states(&BinaryClock, "/1/2/3").unwrap_err(),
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
            states(&model, "/").unwrap(),
            vec![
                StateView {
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
        let states = states(&model, "/0").unwrap();
        assert_eq!(states.len(), 2);
        assert_eq!(
            states[0],
            StateView {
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

            fn properties(&self) -> Vec<crate::Property<Self>> {
                panic!("browsing should not load properties");
            }
        }

        let model = Counter {
            actions_queried: std::cell::Cell::new(false),
        };
        for path in ["/.status", "/.states"] {
            assert_eq!(
                respond(&model, &Method::Get, path).status_code(),
                StatusCode(200)
            );
            assert!(!model.actions_queried.get(), "GET {path}");
        }

        assert_eq!(
            respond(&model, &Method::Get, "/.states/0").status_code(),
            StatusCode(200)
        );
        assert!(model.actions_queried.get());
    }

    #[test]
    fn run_to_completion_endpoint_is_unavailable() {
        assert_eq!(
            respond(&BinaryClock, &Method::Post, "/.runtocompletion").status_code(),
            StatusCode(404)
        );
    }
}
