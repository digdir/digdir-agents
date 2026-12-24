//! The tray icon, which keeps the GUI running while no page is open.
//!
//! macOS and Windows deliver tray and menu events to an event loop on the main thread, which `tao` runs. On Linux the
//! `ksni` backend talks D-Bus from a thread of its own, so the main thread only waits for events and needs no GTK.

use std::{sync::Arc, time::Duration};

use agent::gui::{AgentAction, CoreHandle};
use tokio::{runtime::Runtime, sync::watch};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
};

use crate::{
    settings::Settings,
    view::{PhaseView, State},
};

/// How often the tray asks whether an update is available.
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_hours(6);

/// What reaches the main thread.
#[derive(Debug)]
pub(crate) enum Message {
    State(Box<State>),
    Update(Option<String>),
    /// Starting at login was turned on or off, here or on the page.
    StartAtLogin,
    Menu(MenuEvent),
}

/// What the tray needs.
pub(crate) struct Tray {
    /// The port the page is served on.
    pub(crate) port: u16,
    /// What makes the handoffs the tray opens the page with.
    pub(crate) guard: Arc<crate::security::Guard>,
    pub(crate) core: CoreHandle,
    pub(crate) settings: Arc<Settings>,
    pub(crate) runtime: Runtime,
}

/// Runs the tray on the main thread until Quit, keeping the runtime, which serves the page, alive.
pub(crate) fn run(tray: Tray, states: watch::Receiver<State>) -> ! {
    let state = states.borrow().clone();
    let tray = Shown {
        tray,
        icon: None,
        state,
        update: None,
        menu: None,
    };
    platform::run(tray, states)
}

struct Shown {
    tray: Tray,
    icon: Option<TrayIcon>,
    state: State,
    update: Option<String>,
    /// What the menu shows, so it is built again only when that changes.
    menu: Option<String>,
}

/// What the main loop should do after an event.
enum Next {
    Continue,
    Quit,
}

impl Shown {
    fn create(&mut self) {
        let builder = TrayIconBuilder::new();
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(icon());
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(icon());
        match builder
            .with_tooltip("agentctl")
            .with_menu(Box::new(self.menu()))
            .build()
        {
            Ok(icon) => self.icon = Some(icon),
            Err(error) => eprintln!("agent-gui: no tray icon: {error}"),
        }
    }

    fn show(&self) {
        let menu = self.menu();
        if let Some(icon) = &self.icon {
            icon.set_menu(Some(Box::new(menu)));
        }
    }

    /// The menu for what the tray knows now.
    fn menu(&self) -> Menu {
        let menu = Menu::new();
        let add = |item: &dyn IsMenuItem| {
            if let Err(error) = menu.append(item) {
                eprintln!("agent-gui: could not build the tray menu: {error}");
            }
        };
        let agents = self.state.agents();
        let heading = match &self.state {
            State::Connecting => "Connecting to agentd…".to_owned(),
            State::Unavailable { reason } => format!("agentd: {reason}"),
            State::Current { .. } if agents.is_empty() => "No agents yet".to_owned(),
            State::Current { .. } => format!(
                "{} of {} agents running",
                agents.iter().filter(|agent| agent.phase == PhaseView::Ready).count(),
                agents.len()
            ),
        };
        add(&MenuItem::new(heading, false, None));
        for agent in agents {
            let name = &agent.name;
            let item = |id: &str, label: &str| MenuItem::with_id(format!("{id}:{name}"), label, true, None);
            let mut items: Vec<Box<dyn IsMenuItem>> = Vec::new();
            if agent.phase == PhaseView::Ready {
                for view in &agent.views {
                    let id = view.id();
                    items.push(Box::new(item(
                        &format!("open-{id}"),
                        &format!("Open in {}", view.label()),
                    )));
                }
            }
            // Starting before agentd has recorded a stop would cancel it, so Start waits for the agent to stop.
            // One being deleted may still be asked to run, but agentd refuses to stop it.
            if agent.wants_running && agent.phase != PhaseView::Terminating {
                items.push(Box::new(item("stop", "Stop")));
            } else if agent.phase == PhaseView::Stopped {
                items.push(Box::new(item("start", "Start")));
            }
            let items = items.iter().map(AsRef::as_ref).collect::<Vec<_>>();
            match Submenu::with_items(format!("{name} — {}", agent.label), true, &items) {
                Ok(submenu) => add(&submenu),
                Err(error) => eprintln!("agent-gui: could not build the tray menu: {error}"),
            }
        }
        if let State::Current { forwards, .. } = &self.state
            && !forwards.is_empty()
        {
            add(&PredefinedMenuItem::separator());
            add(&MenuItem::new("Open forwards", false, None));
            for forward in forwards {
                add(&MenuItem::with_id(
                    format!("copy:{}", forward.url),
                    format!("Copy {} of {}: {}", forward.label, forward.agent, forward.url),
                    true,
                    None,
                ));
            }
        }
        add(&PredefinedMenuItem::separator());
        add(&MenuItem::with_id("open", "Open agentctl", true, None));
        add(&MenuItem::with_id("add-agent", "Add agent…", true, None));
        add(&CheckMenuItem::with_id(
            "start-at-login",
            "Start at login",
            true,
            self.tray.settings.starts_at_login(),
            None,
        ));
        if let Some(version) = &self.update {
            add(&MenuItem::with_id(
                "update",
                format!("Update to {version}…"),
                true,
                None,
            ));
        }
        add(&PredefinedMenuItem::separator());
        add(&MenuItem::with_id("quit", "Quit", true, None));
        menu
    }

    /// Takes a new state, and builds the menu again when what it shows changed.
    fn state(&mut self, state: State) {
        self.state = state;
        self.refresh();
    }

    /// Builds the menu again when what it shows changed.
    fn refresh(&mut self) {
        let shown = menu_key(
            &self.state,
            self.update.as_deref(),
            self.tray.settings.starts_at_login(),
        );
        if self.menu.as_ref() != Some(&shown) {
            self.menu = Some(shown);
            self.show();
        }
    }

    fn update(&mut self, version: Option<String>) {
        if self.update != version {
            self.update = version;
            self.menu = Some(menu_key(
                &self.state,
                self.update.as_deref(),
                self.tray.settings.starts_at_login(),
            ));
            self.show();
        }
    }

    fn handle(&self, event: &MenuEvent) -> Next {
        let id = event.id().as_ref();
        match id.split_once(':') {
            None if id == "quit" => return Next::Quit,
            None if id == "open" => self.open_page(""),
            None if id == "update" => self.open_page("settings"),
            None if id == "add-agent" => self.open_page("add-agent"),
            None if id == "start-at-login" => {
                let settings = &self.tray.settings;
                if let Err(error) = settings.set_start_at_login(!settings.starts_at_login()) {
                    eprintln!("agent-gui: {error}");
                }
                // The menu may have checked the item itself, and a change that failed must not look as if it took.
                self.show();
            }
            Some(("copy", url)) => {
                if let Err(error) = copy(url) {
                    eprintln!("agent-gui: could not copy {url}: {error}");
                }
            }
            Some((action, name)) => self.act(action, name),
            None => {}
        }
        Next::Continue
    }

    /// Runs `action` on the agent `name`. A tray's errors reach nobody, so a failure opens the page on what failed,
    /// where it offers the way out the page would, such as setting up SSH or starting anyway.
    fn act(&self, action: &str, name: &str) {
        let core = self.tray.core.clone();
        let name = name.to_owned();
        let page = self.page();
        if let Some(view) = action.strip_prefix("open-") {
            let Ok(view) = serde_json::from_value::<crate::view::ViewKind>(serde_json::Value::String(view.into()))
            else {
                return;
            };
            self.tray.runtime.spawn(async move {
                let ask = match core.open(&name, view.view()).await {
                    Ok(_) => return,
                    Err(agent::gui::OpenError::SshNotSetUp) => vec![("ask", "ssh".to_owned()), ("view", view.id())],
                    Err(agent::gui::OpenError::Failed(error)) => vec![("failed", error)],
                };
                page.open(&name, &ask).await;
            });
            return;
        }
        let action = match action {
            "start" => AgentAction::Start { allow_low_disk: false },
            "stop" => AgentAction::Stop,
            _ => return,
        };
        self.tray.runtime.spawn(async move {
            if let Err(error) = core.agent(&name, action).await {
                let ask = if crate::server::refused_for_low_disk(&error) {
                    vec![("ask", "start-anyway".to_owned())]
                } else {
                    vec![("failed", error)]
                };
                page.open(&name, &ask).await;
            }
        });
    }

    fn open_page(&self, screen: &str) {
        let page = self.page();
        let screen = screen.to_owned();
        self.tray.runtime.spawn(async move {
            let ask = if screen.is_empty() {
                vec![]
            } else {
                vec![("screen", screen)]
            };
            page.open_with(&ask).await;
        });
    }

    fn page(&self) -> Page {
        Page {
            port: self.tray.port,
            guard: Arc::clone(&self.tray.guard),
        }
    }
}

/// The page, which the tray opens on what to show.
struct Page {
    port: u16,
    guard: Arc<crate::security::Guard>,
}

impl Page {
    /// Opens the page on the agent `name`, with what it should ask or say about it.
    async fn open(self, name: &str, ask: &[(&'static str, String)]) {
        let mut fields = vec![("agent", name.to_owned())];
        fields.extend(ask.iter().cloned());
        self.open_with(&fields).await;
    }

    /// Opens the page with a handoff made now, as an action that came first may have outlasted one made before it.
    async fn open_with(self, fields: &[(&'static str, String)]) {
        let mut url = agent::gui::instance::page_url(self.port, &self.guard.handoff());
        for (name, value) in fields {
            url.push('&');
            url.push_str(name);
            url.push('=');
            url.push_str(&fragment_value(value));
        }
        if let Err(error) = agent::launch::open_url(&url).await {
            eprintln!("agent-gui: could not open the browser: {error}");
        }
    }
}

/// `value` as a value in the fragment, which the page reads with `URLSearchParams`.
fn fragment_value(value: &str) -> String {
    use std::fmt::Write as _;

    value.bytes().fold(String::new(), |mut encoded, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
        encoded
    })
}

/// What the menu shows, to tell when it changed.
fn menu_key(state: &State, update: Option<&str>, start_at_login: bool) -> String {
    let agents = state
        .agents()
        .iter()
        .map(|agent| {
            (
                &agent.name,
                &agent.label,
                agent.phase,
                agent.wants_running,
                &agent.views,
            )
        })
        .collect::<Vec<_>>();
    let forwards = match state {
        State::Current { forwards, .. } => forwards.as_slice(),
        _ => &[],
    };
    let heading = match state {
        State::Connecting => "connecting".to_owned(),
        State::Unavailable { reason } => reason.clone(),
        State::Current { .. } => String::new(),
    };
    format!("{heading}{agents:?}{forwards:?}{update:?}{start_at_login}")
}

/// Puts `text` on the clipboard with the command each desktop has for it.
fn copy(text: &str) -> Result<(), String> {
    use std::io::Write as _;

    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip.exe", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    let mut last = String::from("no clipboard command");
    for (program, arguments) in candidates {
        let mut command = std::process::Command::new(program);
        command
            .args(*arguments)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        agent::local::process::configure_hidden(&mut command);
        let child = command.spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                last = format!("could not run {program}: {error}");
                continue;
            }
        };
        if let Some(mut input) = child.stdin.take() {
            input.write_all(text.as_bytes()).map_err(|error| error.to_string())?;
        }
        let status = child.wait().map_err(|error| error.to_string())?;
        if status.success() {
            return Ok(());
        }
        last = format!("{program} exited with {status}");
    }
    Err(last)
}

/// A ring with a dot, drawn in black so that macOS can tint it as a template image.
fn icon() -> Icon {
    const SIZE: u32 = 32;
    let centre = f64::from(SIZE) / 2.0 - 0.5;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let distance = (f64::from(x) - centre).hypot(f64::from(y) - centre);
            let opaque = (11.0..=15.0).contains(&distance) || distance <= 5.0;
            rgba.extend_from_slice(&[0, 0, 0, if opaque { 255 } else { 0 }]);
        }
    }
    Icon::from_rgba(rgba, SIZE, SIZE).unwrap_or_else(|_| unreachable!("the buffer matches the size"))
}

/// Sends each new state, and whether an update is available, to the main thread until it stops listening.
fn forward(tray: &Tray, mut states: watch::Receiver<State>, send: impl Fn(Message) -> bool + Send + Sync + 'static) {
    let send = Arc::new(send);
    let to_main = Arc::clone(&send);
    tray.runtime.spawn(async move {
        while states.changed().await.is_ok() {
            let state = states.borrow_and_update().clone();
            if !to_main(Message::State(Box::new(state))) {
                break;
            }
        }
    });
    let mut start_at_login = tray.settings.start_at_login_changes();
    let changed = Arc::clone(&send);
    tray.runtime.spawn(async move {
        while start_at_login.changed().await.is_ok() {
            if !changed(Message::StartAtLogin) {
                break;
            }
        }
    });
    let settings = Arc::clone(&tray.settings);
    tray.runtime.spawn(async move {
        loop {
            if !send(Message::Update(settings.available().await)) {
                break;
            }
            tokio::time::sleep(UPDATE_CHECK_INTERVAL).await;
        }
    });
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use tao::{
        event::{Event, StartCause},
        event_loop::{ControlFlow, EventLoopBuilder},
    };
    use tokio::sync::watch;
    use tray_icon::menu::MenuEvent;

    use super::{Message, Next, Shown, forward};
    use crate::view::State;

    pub(super) fn run(mut shown: Shown, states: watch::Receiver<State>) -> ! {
        #[cfg_attr(not(target_os = "macos"), expect(unused_mut))]
        let mut event_loop = EventLoopBuilder::<Message>::with_user_event().build();
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS as _};
            // A tray app, with no Dock icon or menu bar of its own.
            event_loop.set_activation_policy(ActivationPolicy::Accessory);
        }
        let proxy = event_loop.create_proxy();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event| {
            let _ = proxy.send_event(Message::Menu(event));
        })));
        let proxy = event_loop.create_proxy();
        forward(&shown.tray, states, move |message| proxy.send_event(message).is_ok());
        event_loop.run(move |event, _, control_flow| {
            *control_flow = ControlFlow::Wait;
            match event {
                // macOS needs the event loop running before an icon can be added.
                Event::NewEvents(StartCause::Init) => shown.create(),
                Event::UserEvent(Message::State(state)) => shown.state(*state),
                Event::UserEvent(Message::Update(version)) => shown.update(version),
                Event::UserEvent(Message::StartAtLogin) => shown.refresh(),
                Event::UserEvent(Message::Menu(event)) => {
                    if matches!(shown.handle(&event), Next::Quit) {
                        *control_flow = ControlFlow::Exit;
                    }
                }
                _ => {}
            }
        })
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use tokio::sync::watch;
    use tray_icon::menu::MenuEvent;

    use super::{Message, Next, Shown, forward};
    use crate::view::State;

    pub(super) fn run(mut shown: Shown, states: watch::Receiver<State>) -> ! {
        let (send, receive) = std::sync::mpsc::channel();
        let menu = send.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event| {
            let _ = menu.send(Message::Menu(event));
        })));
        shown.create();
        forward(&shown.tray, states, move |message| send.send(message).is_ok());
        while let Ok(message) = receive.recv() {
            match message {
                Message::State(state) => shown.state(*state),
                Message::Update(version) => shown.update(version),
                Message::StartAtLogin => shown.refresh(),
                Message::Menu(event) => {
                    if matches!(shown.handle(&event), Next::Quit) {
                        break;
                    }
                }
            }
        }
        std::process::exit(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_travels_in_the_fragment_as_the_page_reads_it() {
        assert_eq!(
            fragment_value("Not starting the agent: 9 GiB free & low"),
            "Not%20starting%20the%20agent%3A%209%20GiB%20free%20%26%20low"
        );
        assert_eq!(fragment_value("vsCode"), "vsCode");
        assert_eq!(fragment_value("blå"), "bl%C3%A5");
    }
}
