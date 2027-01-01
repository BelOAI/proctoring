// SPDX-License-Identifier: Apache-2.0
//! Session-bus endpoint compatible with tauri-plugin-single-instance 2.5.5.

use super::{manage_instance_lock, SingleInstanceCallback};
use dbus::{
    blocking::{stdintf::org_freedesktop_dbus::RequestNameReply, Connection},
    channel::{MatchingReceiver, Sender},
    message::MatchRule,
};
use std::{
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};
use tauri::{
    plugin::{self, TauriPlugin},
    Resource, RunEvent, Runtime,
};

const INTERFACE: &str = "org.SingleInstance.DBus";
const METHOD: &str = "ExecuteCallback";

fn endpoint(identifier: &str) -> (String, String) {
    let name = format!("{identifier}.SingleInstance");
    let path = format!("/{}", name.replace('.', "/").replace('-', "_"));
    (name, path)
}

fn arguments(message: &dbus::Message) -> Option<(Vec<String>, String)> {
    let mut fields = message.iter_init();
    let args = fields.read().ok()?;
    let cwd = fields.read().ok()?;
    (fields.arg_type() == dbus::arg::ArgType::Invalid).then_some((args, cwd))
}

fn register(
    connection: &Connection,
    path: String,
    mut callback: impl FnMut(Vec<String>, String) + Send + 'static,
) {
    let rule = MatchRule::new_method_call()
        .with_interface(INTERFACE)
        .with_member(METHOD)
        .with_path(path);
    connection.start_receive(
        rule,
        Box::new(move |msg, bus| {
            let reply = match arguments(&msg) {
                Some((args, cwd)) => {
                    callback(args, cwd);
                    msg.method_return()
                }
                None => msg.error(
                    &"org.freedesktop.DBus.Error.InvalidArgs".into(),
                    c"Expected argv and cwd",
                ),
            };
            let _ = bus.send(reply);
            true
        }),
    );
}

struct InstanceLock {
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Resource for InstanceLock {}

impl InstanceLock {
    fn listen(connection: Connection, name: String) -> Self {
        let (stop, receiver) = mpsc::channel();
        let worker = thread::spawn(move || {
            while matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                if let Err(error) = connection.process(Duration::from_millis(100)) {
                    tracing::warn!("single-instance: session bus disconnected: {error}");
                    break;
                }
            }
            // Wait for the bus to acknowledge release before an updater restart.
            let _ = connection.release_name(name);
        });
        Self {
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) fn init<R: Runtime>(mut callback: Box<SingleInstanceCallback<R>>) -> TauriPlugin<R> {
    // Acquire the name before other plugins initialize. Let the bus queue early
    // calls until the deep-link plugin AND the app's auth handler are installed.
    let (pending, ready) = mpsc::channel();
    plugin::Builder::new("single-instance")
        .setup(move |app, _| {
            let connection = match Connection::new_session() {
                Ok(connection) => connection,
                Err(error) => {
                    // As upstream, support headless managed hosts without a bus.
                    tracing::warn!("single-instance: session bus unavailable: {error}");
                    return Ok(());
                }
            };
            let (name, path) = endpoint(&app.config().identifier);
            match connection.request_name(name.as_str(), false, false, true)? {
                RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {
                    let handle = app.clone();
                    register(&connection, path, move |args, cwd| {
                        callback(&handle, args, cwd)
                    });
                    pending
                        .send((connection, name))
                        .map_err(|_| "Could not start single-instance listener")?;
                    Ok(())
                }
                RequestNameReply::Exists => {
                    let args: Vec<_> = std::env::args_os()
                        .map(|s| s.to_string_lossy().into_owned())
                        .collect();
                    let cwd = std::env::current_dir()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    let primary = connection.with_proxy(name, path, Duration::from_secs(10));
                    // Never report success on a timeout or a rejected callback.
                    let (): () = primary.method_call(INTERFACE, METHOD, (args, cwd))?;
                    app.cleanup_before_exit();
                    std::process::exit(0);
                }
                RequestNameReply::InQueue => {
                    Err("Unexpected queued single-instance request".into())
                }
            }
        })
        .on_event(move |app, event| {
            if matches!(event, RunEvent::Ready) {
                if let Ok((connection, name)) = ready.try_recv() {
                    manage_instance_lock(app, InstanceLock::listen(connection, name));
                }
            }
        })
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
    };

    struct PrivateBus(Child);

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn forwards_only_valid_calls_and_releases_name_for_restart() {
        // Do not modify DBUS_SESSION_BUS_ADDRESS or touch the user's bus.
        let mut bus = PrivateBus(
            Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("start isolated session bus"),
        );
        let mut address = String::new();
        BufReader::new(bus.0.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let primary = Connection::new_address(address.trim()).unwrap();
        let secondary = Connection::new_address(address.trim()).unwrap();
        let (name, path) = endpoint("com.beloai.proctoring.installed-e2e");
        assert_eq!(name, "com.beloai.proctoring.installed-e2e.SingleInstance");
        assert_eq!(path, "/com/beloai/proctoring/installed_e2e/SingleInstance");
        let claim = |conn: &Connection| {
            conn.request_name(name.as_str(), false, false, true)
                .unwrap()
        };
        assert_eq!(claim(&primary), RequestNameReply::PrimaryOwner);
        assert_eq!(claim(&secondary), RequestNameReply::Exists);
        let (tx, rx) = mpsc::channel();
        register(&primary, path.clone(), move |argv, cwd| {
            tx.send((argv, cwd)).unwrap()
        });
        let lock = InstanceLock::listen(primary, name.clone());
        let proxy = secondary.with_proxy(name.as_str(), path, Duration::from_secs(5));
        let args = vec![
            "proctoring-desktop".to_owned(),
            "proctoring://launch".to_owned(),
        ];
        let malformed: Result<(), dbus::Error> =
            proxy.method_call(INTERFACE, METHOD, (args.clone(), "/tmp", "extra"));
        assert_eq!(
            malformed.unwrap_err().name(),
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );
        assert!(rx.try_recv().is_err());
        let (): () = proxy
            .method_call(
                "org.SingleInstance.DBus",
                "ExecuteCallback",
                (args.clone(), "/tmp"),
            )
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (args, "/tmp".into())
        );
        drop(lock);
        assert_eq!(claim(&secondary), RequestNameReply::PrimaryOwner);
    }
}
