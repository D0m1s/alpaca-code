use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use relm4::gtk::{self, gdk, gio, glib, pango, prelude::*};
use relm4::{Component, ComponentParts, ComponentSender};
use vte4::PtyFlags;
use vte4::prelude::*;

use crate::render::vector;

pub fn alive(pid: Option<i32>) -> bool {
    match pid {
        Some(p) if p > 0 => Path::new(&format!("/proc/{p}")).exists(),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Swallow,
    Ignore,
    Respawn,
    RespawnRearm,
    Exhausted,
}

pub fn respawn_decision(
    kills_pending: bool,
    rooted: bool,
    in_spawned: bool,
    lived: f64,
    budget: i32,
) -> Decision {
    if kills_pending {
        return Decision::Swallow;
    }
    if !rooted || !in_spawned {
        return Decision::Ignore;
    }
    if lived < 3.0 {
        return Decision::Ignore;
    }
    if lived >= 60.0 {
        return Decision::RespawnRearm;
    }
    if budget >= 3 {
        return Decision::Exhausted;
    }
    Decision::Respawn
}

#[derive(Debug, Default)]
pub struct RunState {
    pub starting: bool,
    pub stop_pending: bool,
    pub pid: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Landed {
    Track,
    KillFresh(i32),
    FailedToStart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    KilledAlive(i32),
    Pending,
    Nothing,
}

impl RunState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has_running(&self) -> bool {
        self.starting || alive(self.pid)
    }

    pub fn launch(&mut self) -> bool {
        if self.has_running() {
            return false;
        }
        self.starting = true;
        self.stop_pending = false;
        true
    }

    pub fn on_landed(&mut self, pid: i32, error: Option<String>) -> Landed {
        self.starting = false;
        if error.is_some() || pid <= 0 {
            return Landed::FailedToStart;
        }
        self.pid = Some(pid);
        if self.stop_pending {
            self.stop_pending = false;
            self.pid = None;
            return Landed::KillFresh(pid);
        }
        Landed::Track
    }

    pub fn on_stop(&mut self) -> Stopped {
        match self.pid {
            Some(p) if alive(Some(p)) => {
                self.pid = None;
                self.starting = false;
                Stopped::KilledAlive(p)
            }
            _ if self.starting => {
                self.stop_pending = true;
                Stopped::Pending
            }
            _ => Stopped::Nothing,
        }
    }

    pub fn on_child_exited(&mut self) -> Option<()> {
        if self.pid.is_none() && !self.starting {
            return None;
        }
        self.pid = None;
        Some(())
    }
}

pub fn kill_tree(pid: i32) {
    let pgid = unsafe { libc::getpgid(pid) };
    if pgid < 0 {
        return;
    }
    unsafe {
        let res = libc::killpg(pgid, libc::SIGHUP);
        if res < 0 {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) | Some(libc::EPERM) => return,
                _ => {}
            }
        }
    }
    glib::timeout_add(std::time::Duration::from_millis(2000), move || {
        unsafe {
            let pgid = libc::getpgid(pid);
            if pgid >= 0 {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        glib::ControlFlow::Break
    });
}

pub const VTE_FG: &str = "#e6e8ee";
pub const VTE_BG: &str = "#0d1017";
pub const ANSI: [&str; 16] = [
    "#3a4152", "#ef4444", "#22c55e", "#f2c94c", "#5aa9f8", "#c3a6f7", "#9cdcfe", "#e6e8ee",
    "#5a6375", "#f16a6a", "#4ee08a", "#f6d97e", "#6db5ff", "#cf97f4", "#aee0ff", "#f7f9fc",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipAction {
    Copy,
    Paste,
}

pub fn clip_action(key: gdk::Key, state: gdk::ModifierType) -> Option<ClipAction> {
    let chord = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK;
    let blocked = gdk::ModifierType::ALT_MASK
        | gdk::ModifierType::SUPER_MASK
        | gdk::ModifierType::META_MASK
        | gdk::ModifierType::HYPER_MASK;
    if !state.contains(chord) || state.intersects(blocked) {
        return None;
    }
    if key == gdk::Key::C || key == gdk::Key::c {
        return Some(ClipAction::Copy);
    }
    if key == gdk::Key::V || key == gdk::Key::v {
        return Some(ClipAction::Paste);
    }
    None
}

fn attach_clipboard_keys(t: &vte4::Terminal) {
    let ctrl = gtk::EventControllerKey::new();
    ctrl.set_name(Some("alpaca-clipboard"));
    ctrl.set_propagation_phase(gtk::PropagationPhase::Capture);
    let term = t.downgrade();
    ctrl.connect_key_pressed(move |_, key, _keycode, state| {
        let Some(action) = clip_action(key, state) else {
            return glib::Propagation::Proceed;
        };
        if let Some(term) = term.upgrade() {
            match action {
                ClipAction::Copy if term.has_selection() => {
                    term.copy_clipboard_format(vte4::Format::Text);
                }
                ClipAction::Copy => {}
                ClipAction::Paste => term.paste_clipboard(),
            }
        }
        glib::Propagation::Stop
    });
    t.add_controller(ctrl);
}

fn make_term() -> vte4::Terminal {
    let t = vte4::Terminal::new();
    t.set_scrollback_lines(10_000);
    let mut font = pango::FontDescription::from_string("Noto Sans Mono");
    font.set_absolute_size(13.0 * pango::SCALE as f64);
    t.set_font(Some(&font));
    t.set_cell_height_scale(1.08);
    let fg = gdk::RGBA::parse(VTE_FG).expect("VTE_FG parses");
    let bg = gdk::RGBA::parse(VTE_BG).expect("VTE_BG parses");
    let pal: Vec<gdk::RGBA> = ANSI
        .iter()
        .filter_map(|h| gdk::RGBA::parse(*h).ok())
        .collect();
    let pal: Vec<&gdk::RGBA> = pal.iter().collect();
    t.set_colors(Some(&fg), Some(&bg), &pal);
    attach_clipboard_keys(&t);
    t
}

fn pane_tab(title: &str, ipy: Option<gtk::Image>) -> gtk::Box {
    let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    head.set_css_classes(&["alpaca-panetab"]);
    head.set_valign(gtk::Align::Center);
    if let Some(img) = ipy {
        img.set_valign(gtk::Align::Center);
        head.append(&img);
    }
    let lbl = gtk::Label::new(Some(title));
    lbl.set_css_classes(&["alpaca-panetabname"]);
    head.append(&lbl);
    head
}

struct PaneSlot {
    term: vte4::Terminal,
    pid: Cell<Option<i32>>,
}

#[derive(Debug, Clone)]
pub enum PanesMsg {
    SetRoot(PathBuf),
    LaunchRun {
        argv: Vec<String>,
    },
    StopRun,
    SpawnLanded {
        key: &'static str,
        pid: i32,
        error: Option<String>,
    },
    PaneExited {
        key: &'static str,
    },
    RunExited,
    EnsureCurrent(Option<i32>),
}

#[derive(Debug, Clone)]
pub enum PanesOutput {
    RunStarting,
    RunStatus { running: bool },
}

pub struct Panes {
    nb: gtk::Notebook,
    agent: PaneSlot,
    term: PaneSlot,
    out: PaneSlot,
    root: Option<PathBuf>,
    spawned: HashSet<&'static str>,
    spawned_at: HashMap<&'static str, Instant>,
    kills_pending: HashMap<&'static str, i32>,
    respawns: HashMap<&'static str, i32>,
    run: RunState,
}

#[relm4::component(pub)]
impl Component for Panes {
    type CommandOutput = ();
    type Input = PanesMsg;
    type Output = PanesOutput;
    type Init = ();

    view! {
        #[root]
        gtk::Box {
            set_orientation: gtk::Orientation::Vertical,
            set_spacing: 0,
            set_css_classes: &["alpaca-card"],
            set_overflow: gtk::Overflow::Hidden,
        }
    }

    fn init(_: (), root: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let agent = PaneSlot {
            term: make_term(),
            pid: Cell::new(None),
        };
        let term = PaneSlot {
            term: make_term(),
            pid: Cell::new(None),
        };
        let out = PaneSlot {
            term: make_term(),
            pid: Cell::new(None),
        };

        let out_send = sender.clone();
        out.term.connect_child_exited(move |_t, _status| {
            let _ = out_send.input_sender().send(PanesMsg::RunExited);
        });
        let agent_send = sender.clone();
        agent.term.connect_child_exited(move |_t, _status| {
            let _ = agent_send
                .input_sender()
                .send(PanesMsg::PaneExited { key: "agent" });
        });
        let term_send = sender.clone();
        term.term.connect_child_exited(move |_t, _status| {
            let _ = term_send
                .input_sender()
                .send(PanesMsg::PaneExited { key: "term" });
        });

        let nb = gtk::Notebook::builder()
            .vexpand(true)
            .scrollable(true)
            .build();
        nb.add_css_class("alpaca-panes");
        let pages: [(&vte4::Terminal, &str, &str); 3] = [
            (&agent.term, "Agent", "bot.svg"),
            (&term.term, "Terminal", "prompt.svg"),
            (&out.term, "Output", "terminal.svg"),
        ];
        for (t, title, icon) in pages {
            let sw = gtk::ScrolledWindow::new();
            sw.set_child(Some(t));
            nb.append_page(
                &sw,
                Some(&pane_tab(
                    title,
                    vector::icon(icon).map(|vec| gtk::Image::from_paintable(Some(&vec))),
                )),
            );
        }
        let switch_send = sender.clone();
        nb.connect_switch_page(move |_, _, index| {
            let _ = switch_send
                .input_sender()
                .send(PanesMsg::EnsureCurrent(Some(index as i32)));
        });
        root.append(&nb);

        let model = Panes {
            nb,
            agent,
            term,
            out,
            root: None,
            spawned: HashSet::new(),
            spawned_at: HashMap::new(),
            kills_pending: HashMap::new(),
            respawns: HashMap::new(),
            run: RunState::new(),
        };

        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>, _root: &Self::Root) {
        match msg {
            PanesMsg::SetRoot(p) => self.set_root(p, sender),
            PanesMsg::LaunchRun { argv } => self.launch_run(argv, sender),
            PanesMsg::StopRun => self.stop_run(sender),
            PanesMsg::SpawnLanded { key, pid, error } => {
                self.on_spawn_landed(key, pid, error, sender)
            }
            PanesMsg::PaneExited { key } => self.on_pane_exited(key, sender),
            PanesMsg::RunExited => self.on_run_exited(sender),
            PanesMsg::EnsureCurrent(ix) => self.ensure_current(ix, sender),
        }
    }
}

impl Panes {
    fn has_running_run(&self) -> bool {
        self.run.has_running()
    }

    fn status(&self, sender: ComponentSender<Self>) {
        let _ = sender.output(PanesOutput::RunStatus {
            running: self.has_running_run(),
        });
    }

    fn spawn(
        send: ComponentSender<Panes>,
        key: &'static str,
        term: &vte4::Terminal,
        cwd: Option<&str>,
        argv: &[String],
    ) {
        let envv = crate::support::runctl::pane_environ();
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let envv: Vec<&str> = envv.iter().map(String::as_str).collect();
        let argv0 = argv[0].to_owned();
        let cb_send = send.clone();
        term.spawn_async(
            PtyFlags::DEFAULT,
            cwd,
            &argv,
            &envv,
            glib::SpawnFlags::SEARCH_PATH | glib::SpawnFlags::SEARCH_PATH_FROM_ENVP,
            || {},
            -1,
            None::<&gio::Cancellable>,
            move |res| {
                let (pid, error) = match res {
                    Ok(pid) => (pid.0, None),
                    Err(e) => (0, Some(format!("{e}"))),
                };
                if let Some(e) = &error {
                    eprintln!("spawn failed ({argv0}): {e}");
                }
                let _ = cb_send
                    .input_sender()
                    .send(PanesMsg::SpawnLanded { key, pid, error });
            },
        );
    }

    pub fn live_pids(&self) -> Vec<i32> {
        let mut pids = Vec::new();
        if let Some(pid) = self.run.pid {
            pids.push(pid);
        }
        for slot in [&self.agent, &self.term] {
            if let Some(pid) = slot.pid.get() {
                pids.push(pid);
            }
        }
        pids
    }

    fn set_root(&mut self, path: PathBuf, sender: ComponentSender<Self>) {
        if let Some(pid) = self.run.pid
            && alive(Some(pid))
        {
            kill_tree(pid);
        }
        self.run.pid = None;
        self.kills_pending.clear();
        for (slot, key) in [(&self.agent, "agent"), (&self.term, "term")] {
            if let Some(pid) = slot.pid.get()
                && alive(Some(pid))
            {
                kill_tree(pid);
                self.kills_pending.insert(key, 1);
            }
        }
        self.spawned.clear();
        self.spawned_at.clear();
        self.respawns.clear();
        self.run = RunState::new();
        for slot in [&self.agent, &self.term, &self.out] {
            slot.term.reset(true, true);
        }
        self.root = Some(path);
        self.status(sender.clone());
        let idle_send = sender;
        glib::idle_add_local(move || {
            let _ = idle_send.input_sender().send(PanesMsg::EnsureCurrent(None));
            glib::ControlFlow::Break
        });
    }

    fn ensure_current(&mut self, page_ix: Option<i32>, sender: ComponentSender<Self>) {
        if self.root.is_none() {
            return;
        }
        let i = page_ix
            .or(self.nb.current_page().map(|p| p as i32))
            .unwrap_or(-1);
        if i == 0 && !self.spawned.contains("agent") {
            self.respawns.remove("agent");
            self.spawn_pane("agent", true, sender);
        } else if i == 1 && !self.spawned.contains("term") {
            self.respawns.remove("term");
            self.spawn_pane("term", false, sender);
        }
    }

    fn spawn_pane(&mut self, key: &'static str, is_agent: bool, sender: ComponentSender<Self>) {
        self.spawned.insert(key);
        self.spawned_at.insert(key, Instant::now());
        let argv: Vec<String> = if is_agent {
            vec!["claude".to_owned()]
        } else {
            vec![std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_owned())]
        };
        let term = if is_agent {
            &self.agent.term
        } else {
            &self.term.term
        };
        let cwd = self.root.clone().map(|p| p.to_string_lossy().into_owned());
        Self::spawn(sender, key, term, cwd.as_deref(), &argv);
    }

    fn launch_run(&mut self, argv: Vec<String>, sender: ComponentSender<Self>) {
        if !self.run.launch() {
            return;
        }
        self.nb.set_current_page(Some(2u32));
        self.out.term.reset(true, true);
        let cwd = self.root.clone().map(|p| p.to_string_lossy().into_owned());
        Self::spawn(
            sender.clone(),
            "output",
            &self.out.term,
            cwd.as_deref(),
            &argv,
        );
        let _ = sender.output(PanesOutput::RunStarting);
    }

    fn on_spawn_landed(
        &mut self,
        key: &'static str,
        pid: i32,
        error: Option<String>,
        sender: ComponentSender<Self>,
    ) {
        if key == "output" {
            match self.run.on_landed(pid, error.clone()) {
                Landed::FailedToStart => self.status(sender),
                Landed::KillFresh(p) => kill_tree(p),
                Landed::Track => {
                    if alive(Some(pid)) {
                        self.status(sender);
                    } else {
                        self.run.pid = None;
                        self.status(sender);
                    }
                }
            }
            return;
        }
        let slot = if key == "agent" {
            &self.agent
        } else {
            &self.term
        };
        if pid > 0 {
            slot.pid.set(Some(pid));
        } else {
            slot.pid.set(None);
            self.spawned.remove(key);
        }
    }

    fn stop_run(&mut self, sender: ComponentSender<Self>) {
        if let Stopped::KilledAlive(p) = self.run.on_stop() {
            kill_tree(p);
        }
        self.status(sender);
    }

    fn on_run_exited(&mut self, sender: ComponentSender<Self>) {
        if self.run.on_child_exited().is_some() {
            self.status(sender);
        }
    }

    fn on_pane_exited(&mut self, key: &'static str, sender: ComponentSender<Self>) {
        let kills = *self.kills_pending.get(key).unwrap_or(&0);
        let rooted = self.root.is_some();
        let in_spawned = self.spawned.contains(key);
        let lived = self
            .spawned_at
            .get(key)
            .map_or(f64::INFINITY, |t| t.elapsed().as_secs_f64());
        let budget = *self.respawns.get(key).unwrap_or(&0);
        match respawn_decision(kills > 0, rooted, in_spawned, lived, budget) {
            Decision::Swallow => *self.kills_pending.get_mut(key).unwrap() -= 1,
            Decision::Ignore => {}
            Decision::Respawn => {
                *self.respawns.entry(key).or_insert(0) += 1;
                self.spawn_pane(key, key == "agent", sender);
            }
            Decision::RespawnRearm => {
                self.respawns.insert(key, 0);
                self.spawn_pane(key, key == "agent", sender);
            }
            Decision::Exhausted => {
                self.spawned.remove(key);
                self.status(sender);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alive_rules() {
        assert!(!alive(None), "None pid is never alive");
        assert!(!alive(Some(999_999_999)), "unborn pid is not alive");
        let me: i32 = std::process::id() as i32;
        assert!(alive(Some(me)));
    }

    #[test]
    fn respawns_policy() {
        assert_eq!(
            respawn_decision(true, true, true, 100.0, 0),
            Decision::Swallow
        );
        assert_eq!(
            respawn_decision(false, false, true, 100.0, 0),
            Decision::Ignore
        );
        assert_eq!(
            respawn_decision(false, true, false, 100.0, 0),
            Decision::Ignore
        );
        assert_eq!(
            respawn_decision(false, true, true, 2.0, 0),
            Decision::Ignore
        );
        assert_eq!(
            respawn_decision(false, true, true, 10.0, 0),
            Decision::Respawn
        );
        assert_eq!(
            respawn_decision(false, true, true, 10.0, 2),
            Decision::Respawn
        );
        assert_eq!(
            respawn_decision(false, true, true, 10.0, 3),
            Decision::Exhausted
        );
        assert_eq!(
            respawn_decision(false, true, true, 3_600.0, 1),
            Decision::RespawnRearm
        );
        assert_eq!(
            respawn_decision(false, true, true, 3_600.0, 3),
            Decision::RespawnRearm
        );
    }

    #[test]
    fn clipboard_chords() {
        let cs = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK;
        assert_eq!(clip_action(gdk::Key::C, cs), Some(ClipAction::Copy));
        assert_eq!(clip_action(gdk::Key::c, cs), Some(ClipAction::Copy));
        assert_eq!(clip_action(gdk::Key::V, cs), Some(ClipAction::Paste));
        assert_eq!(clip_action(gdk::Key::v, cs), Some(ClipAction::Paste));
        assert_eq!(
            clip_action(gdk::Key::C, gdk::ModifierType::CONTROL_MASK),
            None
        );
        assert_eq!(
            clip_action(gdk::Key::C, gdk::ModifierType::SHIFT_MASK),
            None
        );
        assert_eq!(clip_action(gdk::Key::C, gdk::ModifierType::empty()), None);
        assert_eq!(clip_action(gdk::Key::X, cs), None);
        assert_eq!(
            clip_action(gdk::Key::C, cs | gdk::ModifierType::ALT_MASK),
            None
        );
        assert_eq!(
            clip_action(gdk::Key::V, cs | gdk::ModifierType::SUPER_MASK),
            None
        );
        assert_eq!(
            clip_action(gdk::Key::V, cs | gdk::ModifierType::META_MASK),
            None
        );
        assert_eq!(
            clip_action(gdk::Key::c, cs | gdk::ModifierType::LOCK_MASK),
            Some(ClipAction::Copy)
        );
    }

    #[test]
    fn run_lifecycle_transitions() {
        let mut st = RunState::new();
        assert!(st.launch());
        assert!(!st.launch());
        assert!(st.has_running());

        assert!(matches!(st.on_landed(4242, None), Landed::Track));
        assert!(st.on_child_exited().is_some());
        assert!(!st.has_running());
        assert!(st.launch(), "relaunch allowed after exit");

        let mut st = RunState::new();
        st.launch();
        assert!(matches!(
            st.on_landed(0, Some("boom".into())),
            Landed::FailedToStart
        ));

        let mut st = RunState::new();
        st.launch();
        assert!(matches!(st.on_stop(), Stopped::Pending));
        assert!(matches!(st.on_landed(77, None), Landed::KillFresh(77)));
        assert!(!st.has_running());

        let mut st = RunState::new();
        st.launch();
        assert!(matches!(st.on_landed(77, None), Landed::Track));
        assert!(matches!(st.on_stop(), Stopped::KilledAlive(77)));
        assert!(!st.has_running());
        assert_eq!(st.on_child_exited(), None);

        assert!(matches!(st.on_stop(), Stopped::Nothing));
    }
}
