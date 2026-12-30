//! An actor system where each server exposes a rewritable single-copy register. Servers do not
//! provide consensus.

use stateright::actor::register::{RegisterActor, RegisterMsg, RegisterMsg::*};
use stateright::actor::{Actor, ActorModel, Id, Network, Out};
use stateright::report::WriteReporter;
use stateright::semantics::LinearizabilityTester;
use stateright::semantics::register::Register;
use stateright::{DfsChecker, Model, Property, Specification, explorer};
use std::borrow::Cow;

type RequestId = u64;
type Value = char;

#[derive(Clone)]
struct SingleCopyActor;

impl Actor for SingleCopyActor {
    type Msg = RegisterMsg<RequestId, Value, ()>;
    type State = Value;
    type Timer = ();
    type Random = ();
    type Storage = ();
    fn on_start(
        &self,
        _id: Id,
        _storage: &Option<Self::Storage>,
        _o: &mut Out<Self>,
    ) -> Self::State {
        Value::default()
    }

    fn on_msg(
        &self,
        _id: Id,
        state: &mut Cow<Self::State>,
        src: Id,
        msg: Self::Msg,
        o: &mut Out<Self>,
    ) {
        match msg {
            Put(req_id, value) => {
                *state.to_mut() = value;
                o.send(src, PutOk(req_id));
            }
            Get(req_id) => {
                o.send(src, GetOk(req_id, **state));
            }
            _ => {}
        }
    }
}

#[derive(Clone)]
struct SingleCopyModelCfg {
    client_count: usize,
    server_count: usize,
    network: Network<<SingleCopyActor as Actor>::Msg>,
}

type SingleCopyModel = ActorModel<
    RegisterActor<SingleCopyActor>,
    SingleCopyModelCfg,
    LinearizabilityTester<Id, Register<Value>>,
>;

impl SingleCopyModelCfg {
    fn into_model(self) -> SingleCopyModel {
        ActorModel::new(
            self.clone(),
            LinearizabilityTester::new(Register(Value::default())),
        )
        .actors((0..self.server_count).map(|_| RegisterActor::Server(SingleCopyActor)))
        .actors((0..self.client_count).map(|_| RegisterActor::Client {
            put_count: 1,
            server_count: self.server_count,
        }))
        .init_network(self.network)
        .record_msg_in(RegisterMsg::record_returns)
        .record_msg_out(RegisterMsg::record_invocations)
    }
}

fn properties() -> [Property<'static, <SingleCopyModel as Model>::State>; 2] {
    [
        Property::always("linearizable", &|state| {
            state.history.serialized_history().is_some()
        }),
        Property::sometimes("value chosen", &|state| {
            for env in state.network.iter_deliverable() {
                if let RegisterMsg::GetOk(_req_id, value) = env.msg {
                    if *value != Value::default() {
                        return true;
                    }
                }
            }
            false
        }),
    ]
}

#[cfg(test)]
#[test]
fn can_model_single_copy_register() {
    use stateright::actor::{ActorModelAction::Deliver, Envelope};

    // Linearizable if only one server. DFS for this one.
    let model = SingleCopyModelCfg {
        client_count: 2,
        server_count: 1,
        network: Network::new_unordered_nonduplicating([]),
    }
    .into_model();
    let report = DfsChecker::default().check(&model, &Specification::new(&properties()));
    report.assert_properties();
    #[rustfmt::skip]
    report.assert_discovery("value chosen", vec![
        Deliver(Envelope { src: Id::from(2), dst: Id::from(0), msg: Put(2, 'B') }),
        Deliver(Envelope { src: Id::from(0), dst: Id::from(2), msg: PutOk(2) }),
        Deliver(Envelope { src: Id::from(2), dst: Id::from(0), msg: Get(4) }),
    ]);
    assert_eq!(report.unique_state_count(), 93);

    // Otherwise (if more than one server) then not linearizabile. BFS this time.
    let model = SingleCopyModelCfg {
        client_count: 2,
        server_count: 2,
        network: Network::new_unordered_nonduplicating([]),
    }
    .into_model();
    let report = model.check(&Specification::new(&properties()));
    #[rustfmt::skip]
    report.assert_discovery("linearizable", vec![
        Deliver(Envelope { src: Id::from(3), dst: Id::from(1), msg: Put(3, 'B') }),
        Deliver(Envelope { src: Id::from(1), dst: Id::from(3), msg: PutOk(3) }),
        Deliver(Envelope { src: Id::from(3), dst: Id::from(0), msg: Get(6) }),
        Deliver(Envelope { src: Id::from(0), dst: Id::from(3), msg: GetOk(6, '\u{0}') }),
    ]);
    #[rustfmt::skip]
    report.assert_discovery("value chosen", vec![
        Deliver(Envelope { src: Id::from(3), dst: Id::from(1), msg: Put(3, 'B') }),
        Deliver(Envelope { src: Id::from(1), dst: Id::from(3), msg: PutOk(3) }),
        Deliver(Envelope { src: Id::from(2), dst: Id::from(0), msg: Put(2, 'A') }),
        Deliver(Envelope { src: Id::from(3), dst: Id::from(0), msg: Get(6) }),
    ]);
    assert_eq!(report.unique_state_count(), 54);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    use stateright::actor::spawn;
    use std::net::{Ipv4Addr, SocketAddrV4};

    env_logger::init_from_env(env_logger::Env::default().default_filter_or("info")); // `RUST_LOG=${LEVEL}` env variable to override

    let mut args = pico_args::Arguments::from_env();
    match args.subcommand()?.as_deref() {
        Some("check") => {
            let client_count = args.opt_free_from_str()?.unwrap_or(2);
            let network = args
                .opt_free_from_str()?
                .unwrap_or(Network::new_unordered_nonduplicating([]));
            println!("Model checking a single-copy register with {client_count} clients.");
            let model = SingleCopyModelCfg {
                client_count,
                server_count: 1,
                network,
            }
            .into_model();
            DfsChecker::parallel().check_with_reporter(
                &model,
                &Specification::new(&properties()),
                WriteReporter::stdout(),
            );
        }
        Some("explore") => {
            let client_count = args.opt_free_from_str()?.unwrap_or(2);
            let address = args
                .opt_free_from_str()?
                .unwrap_or("localhost:3000".to_string());
            let network = args
                .opt_free_from_str()?
                .unwrap_or(Network::new_unordered_nonduplicating([]));
            println!(
                "Exploring state space for single-copy register with {client_count} clients on {address}."
            );
            let model = SingleCopyModelCfg {
                client_count,
                server_count: 1,
                network,
            }
            .into_model();
            explorer::serve_with_check(address, |reporter| {
                DfsChecker::default().check_with_reporter(
                    &model,
                    &Specification::new(&properties()),
                    reporter,
                )
            })?;
        }
        Some("spawn") => {
            let port = 3000;

            println!("  A server that implements a single-copy register.");
            println!("  You can monitor and interact using tcpdump and netcat.");
            println!("  Use `tcpdump -D` if you see error `lo0: No such device exists`.");
            println!("Examples:");
            println!("$ sudo tcpdump -i lo0 -s 0 -nnX");
            println!("$ nc -u localhost {port}");
            println!(
                "{}",
                serde_json::to_string(&RegisterMsg::Put::<RequestId, Value, ()>(1, 'X')).unwrap()
            );
            println!(
                "{}",
                serde_json::to_string(&RegisterMsg::Get::<RequestId, Value, ()>(2)).unwrap()
            );
            println!();

            // WARNING: Omits `ordered_reliable_link` to keep the message
            //          protocol simple for `nc`.
            spawn(
                serde_json::to_vec,
                |bytes| serde_json::from_slice(bytes),
                serde_json::to_vec,
                |bytes| serde_json::from_slice(bytes),
                vec![(
                    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
                    SingleCopyActor,
                )],
            )
            .unwrap();
        }
        _ => {
            println!("USAGE:");
            println!("  ./single-copy-register check [CLIENT_COUNT]");
            println!("  ./single-copy-register explore [CLIENT_COUNT] [ADDRESS] [NETWORK]");
            println!("  ./single-copy-register spawn");
            println!(
                "NETWORK: {}",
                Network::<<SingleCopyActor as Actor>::Msg>::names().join(" | ")
            );
        }
    }

    Ok(())
}
