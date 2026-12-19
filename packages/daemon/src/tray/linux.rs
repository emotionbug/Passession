use super::{Confirmation, icon, open_app, request_stop};
use anyhow::Result;
use futures_util::StreamExt;
use menu::{Action, Menu};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zbus::{Connection, ObjectPath, object_server::InterfaceRef};

mod menu;

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MENU_PATH: ObjectPath<'static> = ObjectPath::from_static_str_unchecked("/MenuBar");

pub(super) fn is_container() -> bool {
    std::env::var_os("container").is_some_and(|value| !value.is_empty())
        || [
            "/.dockerenv",
            "/run/.containerenv",
            "/run/host/container-manager",
            "/run/systemd/container",
            "/.toolboxenv",
            "/.flatpak-info",
        ]
        .iter()
        .any(|path| Path::new(path).exists())
}

pub(super) async fn watcher_available() -> bool {
    let probe = async {
        let bus = Connection::session().await?;
        zbus::fdo::DBusProxy::new(&bus)
            .await?
            .name_has_owner(WATCHER.try_into()?)
            .await
    };
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, probe).await,
        Ok(Ok(true))
    )
}

type Pixmap = (i32, i32, Vec<u8>);

struct Notifier {
    id: String,
    title: String,
    image: Vec<Pixmap>,
}

// The title and icon are constant for the lifetime of this tray child.
#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Notifier {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        &self.id
    }

    #[zbus(property)]
    fn title(&self) -> &str {
        &self.title
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property)]
    fn window_id(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> &[Pixmap] {
        &self.image
    }

    #[zbus(property)]
    fn tool_tip(&self) -> (&str, Vec<Pixmap>, &str, &str) {
        ("", Vec::new(), &self.title, "")
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        MENU_PATH
    }
}

async fn register(
    home: &Path,
    title: String,
    actions: mpsc::UnboundedSender<Action>,
) -> Result<(Connection, zbus::proxy::OwnerChangedStream<'static>)> {
    let (width, height, mut data) = icon()?;
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel.rotate_right(1); // StatusNotifierItem uses network-order ARGB32.
    }
    let menu = Menu::new(&title, actions);
    let notify = Notifier {
        id: format!(
            "sh.paseo.daemon.{}",
            hex::encode(Sha256::digest(home.as_os_str().as_encoded_bytes()))
        ),
        title,
        image: vec![(width.try_into()?, height.try_into()?, data)],
    };
    let name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    let bus = zbus::connection::Builder::session()
        .name(name.as_str())
        .serve_at("/StatusNotifierItem", notify)
        .serve_at(MENU_PATH, menu)
        .build()
        .await?;
    let watcher = zbus::Proxy::new(&bus, WATCHER, "/StatusNotifierWatcher", WATCHER).await?;
    // Subscribe before registration so even an immediate shell restart is observed.
    let changes = watcher.receive_owner_changed().await?;
    watcher
        .call_method("RegisterStatusNotifierItem", &(name,))
        .await?;
    Ok((bus, changes))
}

pub(super) async fn run(home: &Path, title: String, cancel: CancellationToken) -> Result<()> {
    let (actions, mut requests) = mpsc::unbounded_channel();
    let (bus, mut changes) = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        result = tokio::time::timeout(PROBE_TIMEOUT, register(home, title, actions)) => result??,
    };
    let menu: InterfaceRef<Menu> = bus.object_server().interface(MENU_PATH).await?;
    let mut confirmation = Confirmation::default();
    loop {
        let deadline = confirmation.0;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            // A new watcher needs a new registration. The parent retries after exit.
            _ = changes.next() => break,
            _ = bus.closed() => break,
            action = requests.recv() => match action {
                Some(Action::Open) => {
                    let home = home.to_owned();
                    tokio::spawn(async move { open_app(&home).await });
                }
                Some(Action::Confirm) if confirmation.confirmed() => {
                    request_stop()?;
                    break;
                }
                Some(Action::Stop) if confirmation.0.is_none() => {
                    confirmation.arm();
                    Menu::set_armed(&menu, true).await?;
                }
                Some(_) => {},
                None => break,
            },
            _ = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                if confirmation.expire() {
                    Menu::set_armed(&menu, false).await?;
                }
            }
        }
    }
    Ok(())
}
