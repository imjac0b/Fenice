//! Fenice's single window.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use gpui::{
    Animation, AnimationExt as _, App, ClickEvent, Context, FocusHandle, Hsla, Image, ImageFormat, PathPromptOptions,
    SharedString, Task, Window, WindowAppearance, actions, div, img, prelude::*, px, relative, rgb,
};

use crate::client_mod;
use crate::installer::{self, Cancel, Cancelled};
use crate::ipa_patch::{self, Patched};
use crate::manifest::{self, Release};
use crate::platform::{self, Arch};
use crate::self_update::{self, AppRelease};
use crate::stable_patch::{self, Distribution};
use crate::FeniceUpdate;

actions!(fenice, [CheckForUpdates, Install, Quit]);

const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Show in Finder"
} else if cfg!(target_os = "linux") {
    "Show in Files"
} else {
    "Show in Explorer"
};

struct Installed {
    path: PathBuf,
    /// The Phoenix host version Fenice installed, if Fenice installed it.
    version: Option<String>,
    /// Version read from the installed app bundle when Fenice did not install it.
    foreign_version: Option<String>,
}

impl Installed {
    fn effective_version(&self) -> Option<&str> {
        self.version.as_deref().or(self.foreign_version.as_deref())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Phoenix,
    StableClient,
    Ipa,
}

#[derive(Clone, PartialEq)]
enum Phase {
    Idle,
    Checking,
    Working { status: SharedString, fraction: Option<f32> },
    Finished(SharedString),
    Failed(SharedString),
}

enum Message {
    Progress(String, Option<f32>),
    Done(anyhow::Result<(Release, Vec<PathBuf>)>),
}

enum IpaMessage {
    Progress(String, Option<f32>),
    Done(anyhow::Result<Patched>),
}

pub struct Fenice {
    arch: Arch,
    active_tab: ActiveTab,
    latest: Option<Release>,
    installed: Option<Installed>,
    stable: stable_patch::Status,
    /// The IPA chosen on the IPA tab, and the patched IPA once written.
    ipa_input: Option<PathBuf>,
    ipa_output: Option<PathBuf>,
    phase: Phase,
    cancel: Option<Cancel>,
    updating_self: bool,
    focus: FocusHandle,
    icon: Arc<Image>,
    _task: Option<Task<()>>,
}

impl Fenice {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus);
        cx.observe_window_appearance(window, |_, _, cx| cx.notify()).detach();
        let mut this = Self {
            arch: platform::host_arch(),
            active_tab: ActiveTab::Phoenix,
            latest: None,
            installed: None,
            stable: stable_patch::status(),
            ipa_input: None,
            ipa_output: None,
            phase: Phase::Idle,
            cancel: None,
            updating_self: false,
            focus,
            icon: Arc::new(Image::from_bytes(
                ImageFormat::Png,
                include_bytes!("../assets/icon.png").to_vec(),
            )),
            _task: None,
        };
        this.refresh_installed();
        this.check_for_updates(cx);
        this
    }

    fn is_busy(&self) -> bool {
        matches!(self.phase, Phase::Checking | Phase::Working { .. })
    }

    fn update_available(&self) -> bool {
        match (&self.latest, &self.installed) {
            (Some(latest), Some(installed)) => installed.effective_version() != Some(latest.version.as_str()),
            (Some(_), None) => true,
            _ => false,
        }
    }

    fn refresh_installed(&mut self) {
        let versions = platform::recorded_versions();
        self.installed = platform::installed_candidates()
            .into_iter()
            .find(|path| platform::is_installed(path))
            .map(|path| {
                let version = versions.get(&path.display().to_string()).cloned();
                let foreign_version = if version.is_none() {
                    platform::foreign_version(&path)
                } else {
                    None
                };
                Installed { path, version, foreign_version }
            });
        self.stable = stable_patch::status();
    }

    // MARK: Actions

    fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.phase = Phase::Checking;
        let arch = self.arch;
        let lookup = cx.background_executor().spawn(async move {
            let phoenix = manifest::latest(arch);
            let fenice = self_update::check().ok().flatten();
            (phoenix, fenice)
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            let (result, fenice) = lookup.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(release) => {
                        this.latest = Some(release);
                        this.phase = Phase::Idle;
                    }
                    Err(error) => this.phase = Phase::Failed(error.to_string().into()),
                }
                cx.set_global(FeniceUpdate(fenice));
                this.refresh_installed();
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn install(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.phase = Phase::Working {
            status: "Looking up the latest Phoenix build…".into(),
            fraction: None,
        };
        let cancel = Cancel::default();
        self.cancel = Some(cancel.clone());
        let arch = self.arch;

        let (sender, mut receiver) = futures::channel::mpsc::unbounded();
        std::thread::spawn(move || {
            let progress = sender.clone();
            let last = std::cell::RefCell::new((String::new(), -1.0f32, Instant::now()));
            let report = move |status: String, fraction: Option<f32>| {
                // Only pass on visible changes, so the UI isn't flooded during the download.
                let mut last = last.borrow_mut();
                let value = fraction.unwrap_or(-1.0);
                if status != last.0
                    || (value - last.1).abs() >= 0.005
                    || last.2.elapsed() >= Duration::from_millis(250)
                {
                    let _ = progress.unbounded_send(Message::Progress(status.clone(), fraction));
                    *last = (status, value, Instant::now());
                }
            };
            let result = manifest::latest(arch).and_then(|release| {
                cancel.check()?;
                let paths = installer::install(&release, &cancel, &report)?;
                Ok((release, paths))
            });
            let _ = sender.unbounded_send(Message::Done(result));
        });

        self._task = Some(cx.spawn(async move |this, cx| {
            while let Some(message) = receiver.next().await {
                let _ = this.update(cx, |this, cx| {
                    this.handle(message);
                    cx.notify();
                });
            }
        }));
        cx.notify();
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::Progress(status, fraction) => {
                if self.is_busy() {
                    self.phase = Phase::Working {
                        status: status.into(),
                        fraction,
                    };
                }
            }
            Message::Done(result) => {
                self.cancel = None;
                self.phase = match result {
                    Ok((release, paths)) => {
                        let recorded = platform::record_version(&release.version, &paths);
                        let message = format!("Installed Discord Phoenix {}.", release.version);
                        self.latest = Some(release);
                        match recorded {
                            Ok(()) => Phase::Finished(message.into()),
                            Err(error) => Phase::Failed(
                                format!("{message} Fenice couldn't record the version: {error}").into(),
                            ),
                        }
                    }
                    Err(error) if error.is::<Cancelled>() => Phase::Idle,
                    Err(error) => Phase::Failed(format!("{error:#}").into()),
                };
                self.refresh_installed();
            }
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
            self.phase = Phase::Working {
                status: "Cancelling…".into(),
                fraction: None,
            };
            cx.notify();
        }
    }

    fn open(&mut self, cx: &mut Context<Self>) {
        if let Some(installed) = &self.installed
            && let Err(error) = platform::open(&installed.path)
        {
            self.phase = Phase::Failed(format!("Could not open Phoenix: {error}").into());
            cx.notify();
        }
    }

    fn reveal(&mut self, cx: &mut Context<Self>) {
        if let Some(installed) = &self.installed
            && let Err(error) = platform::reveal(&installed.path)
        {
            self.phase = Phase::Failed(format!("Could not show Phoenix: {error}").into());
            cx.notify();
        }
    }

    fn open_plugins_folder(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = client_mod::open_plugins_dir() {
            self.phase = Phase::Failed(format!("Could not open plugins folder: {error}").into());
            cx.notify();
        }
    }

    fn inject_client_mod(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let Some(path) = self.installed.as_ref().map(|i| i.path.clone()) else {
            return;
        };
        self.phase = Phase::Working {
            status: "Injecting Fenice client mod…".into(),
            fraction: None,
        };
        cx.notify();

        let task = cx
            .background_executor()
            .spawn(async move { client_mod::inject_installed(&path) });
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.phase = match result {
                    Ok(()) => Phase::Finished(
                        "Fenice client mod injected. Open Discord Settings → Fenice.".into(),
                    ),
                    Err(error) => Phase::Failed(format!("Client mod injection failed: {error:#}").into()),
                };
                this.refresh_installed();
                cx.notify();
            });
        }));
    }

    /// Queues a distribution switch in the stable client and relaunches it so it runs the switch.
    fn switch_stable(&mut self, target: Distribution, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let working = match target {
            Distribution::Phoenix => "Patching Discord and queueing the switch to Phoenix…",
            Distribution::App => "Queueing the switch back to stable Discord…",
        };
        self.phase = Phase::Working { status: working.into(), fraction: None };
        cx.notify();

        let task = cx.background_executor().spawn(async move {
            // Quit Discord first so Fenice never rewrites a running, memory-mapped binary.
            stable_patch::quit_discord()?;
            stable_patch::request_switch(target)?;
            stable_patch::open_discord()?;
            anyhow::Ok(target)
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.phase = match result {
                    Ok(Distribution::Phoenix) => Phase::Finished(
                        "Discord is reopening. It will download Phoenix in the background, then relaunch into Phoenix.".into(),
                    ),
                    Ok(Distribution::App) => Phase::Finished(
                        "Discord is reopening on the stable client.".into(),
                    ),
                    Err(error) => Phase::Failed(format!("{error:#}").into()),
                };
                this.refresh_installed();
                cx.notify();
            });
        }));
    }

    /// Removes Fenice's patch from the stable client's core.asar.
    fn unpatch_stable(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.phase = Phase::Working { status: "Removing the Fenice patch…".into(), fraction: None };
        cx.notify();
        let task = cx.background_executor().spawn(async move {
            stable_patch::quit_discord()?;
            stable_patch::unpatch()
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.phase = match result {
                    Ok(()) => Phase::Finished("Patch removed. Reopen Discord to apply.".into()),
                    Err(error) => Phase::Failed(format!("{error:#}").into()),
                };
                this.refresh_installed();
                cx.notify();
            });
        }));
    }

    /// Patches the client-downloaded Phoenix host's access gate and launches Discord.
    fn patch_stable_phoenix(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.phase = Phase::Working { status: "Patching the Phoenix host…".into(), fraction: None };
        cx.notify();
        let task = cx.background_executor().spawn(async move {
            stable_patch::quit_discord()?;
            let patched = stable_patch::patch_installed_phoenix()?;
            stable_patch::open_discord()?;
            anyhow::Ok(patched)
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.phase = match result {
                    Ok(true) => Phase::Finished("Phoenix host patched. Discord is reopening.".into()),
                    Ok(false) => Phase::Finished("Discord is reopening.".into()),
                    Err(error) => Phase::Failed(format!("{error:#}").into()),
                };
                this.refresh_installed();
                cx.notify();
            });
        }));
    }

    fn open_discord(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = stable_patch::open_discord() {
            self.phase = Phase::Failed(format!("Could not open Discord: {error}").into());
            cx.notify();
        }
    }

    /// Opens a file picker to choose the stable Discord `.ipa` to patch.
    fn choose_ipa(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            let picked = match receiver.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            if let Some(path) = picked {
                let _ = this.update(cx, |this, cx| {
                    this.ipa_input = Some(path);
                    this.ipa_output = None;
                    if !this.is_busy() {
                        this.phase = Phase::Idle;
                    }
                    cx.notify();
                });
            }
        }));
    }

    /// Prompts for an output path, then patches the chosen IPA's Phoenix framework in the background.
    fn patch_ipa(&mut self, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let Some(input) = self.ipa_input.clone() else {
            return;
        };
        let directory = input.parent().map(|parent| parent.to_owned()).unwrap_or_default();
        let suggested = suggested_output_name(&input);
        let path_receiver = cx.prompt_for_new_path(&directory, Some(&suggested));

        self._task = Some(cx.spawn(async move |this, cx| {
            let output = match path_receiver.await {
                Ok(Ok(Some(path))) => path,
                _ => return,
            };

            let cancel = Cancel::default();
            if this
                .update(cx, |this, cx| {
                    this.phase = Phase::Working { status: "Reading the IPA…".into(), fraction: None };
                    this.cancel = Some(cancel.clone());
                    this.ipa_output = None;
                    cx.notify();
                })
                .is_err()
            {
                return;
            }

            let (sender, mut receiver) = futures::channel::mpsc::unbounded();
            let worker_input = input.clone();
            let worker_output = output.clone();
            let worker_cancel = cancel.clone();
            std::thread::spawn(move || {
                let last = std::cell::RefCell::new((String::new(), -1.0f32, Instant::now()));
                let report = |status: String, fraction: Option<f32>| {
                    // Only pass on visible changes, so the UI isn't flooded while repackaging.
                    let mut last = last.borrow_mut();
                    let value = fraction.unwrap_or(-1.0);
                    if status != last.0
                        || (value - last.1).abs() >= 0.005
                        || last.2.elapsed() >= Duration::from_millis(250)
                    {
                        let _ = sender.unbounded_send(IpaMessage::Progress(status.clone(), fraction));
                        *last = (status, value, Instant::now());
                    }
                };
                let result = ipa_patch::patch_ipa(&worker_input, &worker_output, &worker_cancel, &report);
                let _ = sender.unbounded_send(IpaMessage::Done(result));
            });

            while let Some(message) = receiver.next().await {
                let finished = this.update(cx, |this, cx| {
                    let done = match message {
                        IpaMessage::Progress(status, fraction) => {
                            if this.is_busy() {
                                this.phase = Phase::Working { status: status.into(), fraction };
                            }
                            false
                        }
                        IpaMessage::Done(result) => {
                            this.cancel = None;
                            this.phase = match result {
                                Ok(patched) => {
                                    let sites = patched.gate_sites;
                                    let launcher = if patched.forced_launch {
                                        "launcher forced to Phoenix"
                                    } else {
                                        "launcher unchanged (symbol not found)"
                                    };
                                    this.ipa_output = Some(patched.output);
                                    Phase::Finished(
                                        format!(
                                            "Patched {sites} access site{}, {launcher}. The IPA is unsigned — sign it with a sideloading tool (TrollStore, Sideloadly, AltStore), then install it.",
                                            if sites == 1 { "" } else { "s" }
                                        )
                                        .into(),
                                    )
                                }
                                Err(error) if error.is::<Cancelled>() => Phase::Idle,
                                Err(error) => Phase::Failed(format!("{error:#}").into()),
                            };
                            true
                        }
                    };
                    cx.notify();
                    done
                });
                if !matches!(finished, Ok(false)) {
                    break;
                }
            }
        }));
    }

    fn reveal_ipa_output(&mut self, cx: &mut Context<Self>) {
        if let Some(output) = &self.ipa_output
            && let Err(error) = platform::reveal(output)
        {
            self.phase = Phase::Failed(format!("Could not show the IPA: {error}").into());
            cx.notify();
        }
    }

    fn update_fenice(&mut self, release: AppRelease, cx: &mut Context<Self>) {
        if self.updating_self {
            return;
        }
        self.updating_self = true;
        cx.notify();
        let task = cx.background_executor().spawn(async move { self_update::apply(&release) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.updating_self = false;
                match result {
                    Ok(true) => cx.quit(),
                    Ok(false) => cx.notify(),
                    Err(error) => {
                        this.phase = Phase::Failed(format!("Could not update Fenice: {error:#}").into());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    // MARK: Text

    fn installed_description(&self) -> String {
        let Some(installed) = &self.installed else {
            return "Not installed".into();
        };
        if let Some(version) = &installed.version {
            return version.clone();
        }
        match &installed.foreign_version {
            Some(version) => format!("{version} (not installed by Fenice)"),
            None => "Unknown version".into(),
        }
    }

    fn latest_description(&self) -> String {
        match (&self.latest, &self.phase) {
            (Some(latest), _) => latest.version.clone(),
            (None, Phase::Checking) => "Checking…".into(),
            _ => "—".into(),
        }
    }

    fn primary_title(&self) -> &'static str {
        match (&self.installed, self.update_available()) {
            (None, _) => "Install",
            (Some(_), true) => "Update",
            (Some(_), false) => "Reinstall",
        }
    }
}

// MARK: - Rendering

#[derive(Clone, Copy)]
struct Theme {
    background: Hsla,
    card: Hsla,
    text: Hsla,
    secondary: Hsla,
    button: Hsla,
    button_hover: Hsla,
    border: Hsla,
    accent: Hsla,
    accent_hover: Hsla,
    track: Hsla,
    success: Hsla,
    failure: Hsla,
}

impl Theme {
    fn for_appearance(appearance: WindowAppearance) -> Self {
        let dark = matches!(appearance, WindowAppearance::Dark | WindowAppearance::VibrantDark);
        if dark {
            Self {
                background: rgb(0x1E1E1E).into(),
                card: rgb(0x2A2A2A).into(),
                text: rgb(0xF2F2F2).into(),
                secondary: rgb(0x9A9A9A).into(),
                button: rgb(0x3A3A3A).into(),
                button_hover: rgb(0x474747).into(),
                border: rgb(0x444444).into(),
                accent: rgb(0xF0562C).into(),
                accent_hover: rgb(0xFF6A3D).into(),
                track: rgb(0x3A3A3A).into(),
                success: rgb(0x4CD964).into(),
                failure: rgb(0xFF6B6B).into(),
            }
        } else {
            Self {
                background: rgb(0xF6F6F6).into(),
                card: rgb(0xEAEAEA).into(),
                text: rgb(0x1D1D1F).into(),
                secondary: rgb(0x6E6E73).into(),
                button: rgb(0xFFFFFF).into(),
                button_hover: rgb(0xF0F0F0).into(),
                border: rgb(0xD2D2D7).into(),
                accent: rgb(0xE8481F).into(),
                accent_hover: rgb(0xF25A2F).into(),
                track: rgb(0xDCDCDC).into(),
                success: rgb(0x248A3D).into(),
                failure: rgb(0xD70015).into(),
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ButtonStyle {
    Plain,
    Prominent,
}

fn button(
    id: &'static str,
    label: &'static str,
    style: ButtonStyle,
    enabled: bool,
    theme: Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (background, hover, text) = match style {
        ButtonStyle::Plain => (theme.button, theme.button_hover, theme.text),
        ButtonStyle::Prominent => (theme.accent, theme.accent_hover, gpui::white()),
    };
    let base = div()
        .id(id)
        .px_4()
        .py(px(7.))
        .rounded_md()
        .text_sm()
        .font_weight(gpui::FontWeight::MEDIUM)
        .bg(background)
        .text_color(text)
        .when(style == ButtonStyle::Plain, |this| this.border_1().border_color(theme.border))
        .child(label);
    if enabled {
        base.cursor_pointer()
            .hover(move |this| this.bg(hover))
            .on_click(on_click)
    } else {
        base.opacity(0.45)
    }
}

/// A smaller button for sitting inline inside an info row, so the row doesn't get tall.
fn small_button(
    id: &'static str,
    label: &'static str,
    style: ButtonStyle,
    enabled: bool,
    theme: Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (background, hover, text) = match style {
        ButtonStyle::Plain => (theme.button, theme.button_hover, theme.text),
        ButtonStyle::Prominent => (theme.accent, theme.accent_hover, gpui::white()),
    };
    let base = div()
        .id(id)
        .px(px(10.))
        .py(px(3.))
        .rounded_md()
        .text_xs()
        .font_weight(gpui::FontWeight::MEDIUM)
        .bg(background)
        .text_color(text)
        .when(style == ButtonStyle::Plain, |this| this.border_1().border_color(theme.border))
        .child(label);
    if enabled {
        base.cursor_pointer().hover(move |this| this.bg(hover)).on_click(on_click)
    } else {
        base.opacity(0.45)
    }
}

/// Suggests a name for the patched IPA, derived from the input's file name.
fn suggested_output_name(input: &std::path::Path) -> String {
    let stem = input.file_stem().map(|stem| stem.to_string_lossy().into_owned());
    match stem {
        Some(stem) if !stem.is_empty() => format!("{stem}-phoenix.ipa"),
        _ => "Discord-phoenix.ipa".to_owned(),
    }
}

impl Fenice {
    fn status_summary(&self) -> (SharedString, SharedString) {
        match &self.phase {
            Phase::Checking => (
                "Checking for updates…".into(),
                "Looking up the latest Phoenix build.".into(),
            ),
            Phase::Working { status, .. } => {
                let heading = if self.installed.is_some() { "Updating…" } else { "Installing…" };
                (heading.into(), status.clone())
            }
            Phase::Finished(message) => ("Installed".into(), message.clone()),
            Phase::Failed(message) => ("Failed".into(), message.clone()),
            Phase::Idle => match (&self.installed, &self.latest) {
                (None, Some(latest)) => (
                    "Ready to install".into(),
                    format!("Discord Phoenix {}", latest.version).into(),
                ),
                (None, None) => (
                    "Not installed".into(),
                    "Discord Phoenix is not installed yet.".into(),
                ),
                (Some(installed), Some(latest)) if self.update_available() => {
                    let detail = match installed.effective_version() {
                        Some(current) => format!("{current} → {}", latest.version),
                        None => format!("Latest {}", latest.version),
                    };
                    ("Update available".into(), detail.into())
                }
                (Some(_), Some(latest)) => (
                    "Up to date".into(),
                    format!("Discord Phoenix {}", latest.version).into(),
                ),
                (Some(_), None) => (
                    "Installed".into(),
                    self.installed_description().into(),
                ),
            },
        }
    }

    fn render_header(&self, theme: Theme) -> impl IntoElement {
        let icon = img(self.icon.clone()).size(px(44.)).flex_none();

        div()
            .flex()
            .items_center()
            .gap(px(14.))
            .w_full()
            .child(icon)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_lg()
                                    .line_height(px(22.))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .child("Fenice"),
                            )
                            .child(
                                div()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded_full()
                                    .bg(theme.card)
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_xs()
                                    .line_height(px(14.))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.secondary)
                                    .child(format!("v{}", self_update::CURRENT_VERSION)),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.secondary)
                            .child("Discord Phoenix updater and client mod"),
                    ),
            )
    }

    fn render_tabs(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = |id: &'static str, label: &'static str, target: ActiveTab| {
            let active = self.active_tab == target;
            div()
                .id(id)
                .pb(px(8.))
                .cursor_pointer()
                .text_sm()
                .font_weight(if active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::MEDIUM
                })
                .text_color(if active { theme.text } else { theme.secondary })
                .border_b_2()
                .border_color(if active { theme.accent } else { gpui::transparent_black() })
                .hover(move |this| this.text_color(theme.text))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.active_tab != target {
                        this.active_tab = target;
                        // Phase is shared across tabs; clear a finished/failed banner so it doesn't
                        // follow the user from one tab to another.
                        if !this.is_busy() {
                            this.phase = Phase::Idle;
                        }
                        if target == ActiveTab::StableClient {
                            this.stable = stable_patch::status();
                        }
                    }
                    cx.notify();
                }))
                .child(label)
        };

        div()
            .flex()
            .items_center()
            .gap(px(20.))
            .w_full()
            .border_b_1()
            .border_color(theme.card)
            .child(tab("tab-phoenix", "Phoenix", ActiveTab::Phoenix))
            .child(tab("tab-stable", "Stable Client", ActiveTab::StableClient))
            .child(tab("tab-ipa", "IPA", ActiveTab::Ipa))
    }

    fn render_status_card(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();
        let working = matches!(self.phase, Phase::Working { .. });
        let (title, detail) = self.status_summary();
        let title_color = match &self.phase {
            Phase::Finished(_) => theme.success,
            Phase::Failed(_) => theme.failure,
            _ => theme.text,
        };
        let primary_style = if self.installed.is_none() || self.update_available() {
            ButtonStyle::Prominent
        } else {
            ButtonStyle::Plain
        };
        let primary = if working {
            button(
                "cancel",
                "Cancel",
                ButtonStyle::Plain,
                self.cancel.is_some(),
                theme,
                cx.listener(|this, _, _, cx| this.cancel(cx)),
            )
            .into_any_element()
        } else {
            button(
                "install",
                self.primary_title(),
                primary_style,
                !busy,
                theme,
                cx.listener(|this, _, _, cx| this.install(cx)),
            )
            .into_any_element()
        };

        let progress_bar = match &self.phase {
            Phase::Working { fraction, .. } => {
                let track = div()
                    .relative()
                    .w_full()
                    .h(px(6.))
                    .rounded_full()
                    .bg(theme.track)
                    .overflow_hidden();
                let bar = match fraction {
                    Some(fraction) => track
                        .child(
                            div()
                                .absolute()
                                .h_full()
                                .rounded_full()
                                .bg(theme.accent)
                                .w(relative(fraction.clamp(0., 1.))),
                        )
                        .into_any_element(),
                    None => track
                        .child(
                            div()
                                .absolute()
                                .h_full()
                                .w(relative(0.3))
                                .rounded_full()
                                .bg(theme.accent)
                                .with_animation(
                                    "indeterminate",
                                    Animation::new(Duration::from_millis(1400)).repeat(),
                                    |bar, delta| bar.left(relative(delta * 1.3 - 0.3)),
                                ),
                        )
                        .into_any_element(),
                };
                Some(bar)
            }
            _ => None,
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .w_full()
            .px_4()
            .py(px(14.))
            .rounded_lg()
            .bg(theme.card)
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .w_full()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(title_color)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.secondary)
                                    .child(detail),
                            ),
                    )
                    .child(div().flex_none().child(primary)),
            )
            .children(progress_bar)
    }

    /// The Phoenix tab's lower section: version/arch rows plus the client mod (Phoenix-only), which
    /// used to be its own tab.
    fn render_phoenix_details(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();
        let installed = self.installed.is_some();
        let injected = self
            .installed
            .as_ref()
            .is_some_and(|i| client_mod::is_injected(&i.path));
        let plugin_count = client_mod::installed_plugin_count();

        let row = |label: &'static str, right: gpui::AnyElement| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .py(px(6.))
                .px(px(2.))
                .border_b_1()
                .border_color(theme.card)
                .child(div().text_color(theme.secondary).child(label))
                .child(right)
        };
        let value = |text: String| {
            div().font_weight(gpui::FontWeight::MEDIUM).child(text).into_any_element()
        };

        // Client mod lives here because it only applies to Phoenix: status plus an inject button.
        let mod_cell = if !installed {
            div().text_color(theme.secondary).child("Install Phoenix first").into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if injected { theme.success } else { theme.secondary })
                        .child(if injected { "Active" } else { "Not injected" }),
                )
                .child(small_button(
                    "inject-mod",
                    if injected { "Re-inject" } else { "Inject" },
                    if injected { ButtonStyle::Plain } else { ButtonStyle::Prominent },
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| this.inject_client_mod(cx)),
                ))
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .w_full()
            .border_t_1()
            .border_color(theme.card)
            .text_sm()
            .child(row("Installed", value(self.installed_description())))
            .child(row("Latest", value(self.latest_description())))
            .child(row("Architecture", value(self.arch.label().into())))
            .child(row("Client mod", mod_cell))
            .child(row(
                "Plugins",
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().font_weight(gpui::FontWeight::MEDIUM).child(format!("{plugin_count}")))
                    .child(small_button(
                        "plugins-folder",
                        "Open Folder",
                        ButtonStyle::Plain,
                        true,
                        theme,
                        cx.listener(|this, _, _, cx| this.open_plugins_folder(cx)),
                    ))
                    .into_any_element(),
            ))
    }

    fn render_stable_tab(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();
        let installed = self.stable.core.is_some();
        let patched = self.stable.patched;
        let on_phoenix = self.stable.launcher == Some(Distribution::Phoenix);
        let pending = self.stable.pending;
        let needs_host_patch = self.stable.phoenix_host_patched == Some(false);

        let (title, title_color, detail) =
            match (&self.phase, installed, pending, on_phoenix, needs_host_patch) {
                (Phase::Working { status, .. }, ..) => ("Working…", theme.text, status.to_string()),
                (Phase::Failed(msg), ..) => ("Failed", theme.failure, msg.to_string()),
                (_, false, ..) => (
                    "Discord (stable) not found",
                    theme.text,
                    "Install the stable Discord desktop client first.".to_owned(),
                ),
                (_, _, Some(_), ..) => (
                    "Switch pending",
                    theme.text,
                    "Open Discord to finish.".to_owned(),
                ),
                (_, _, None, true, true) => (
                    "Phoenix host needs patching",
                    theme.text,
                    "Patch the downloaded Phoenix host to remove the Nitro gate, then reopen Discord."
                        .to_owned(),
                ),
                (_, _, None, true, false) => (
                    "On Phoenix",
                    theme.success,
                    "The launcher starts Discord Phoenix.".to_owned(),
                ),
                (_, _, None, false, _) => (
                    "Stable client",
                    theme.text,
                    "Unlock Discord's own switch to Phoenix.".to_owned(),
                ),
            };

        // The primary action: open Discord to finish a pending switch, patch an unpatched Phoenix
        // host once Discord downloads it, else toggle the distribution.
        let primary: Option<gpui::AnyElement> = if !installed {
            None
        } else if pending.is_some() {
            Some(
                button(
                    "stable-open",
                    "Open Discord",
                    ButtonStyle::Prominent,
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| this.open_discord(cx)),
                )
                .into_any_element(),
            )
        } else if on_phoenix && needs_host_patch {
            Some(
                button(
                    "stable-patch-host",
                    "Patch & open Phoenix",
                    ButtonStyle::Prominent,
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| this.patch_stable_phoenix(cx)),
                )
                .into_any_element(),
            )
        } else if on_phoenix {
            Some(
                button(
                    "stable-to-app",
                    "Switch back to stable",
                    ButtonStyle::Plain,
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| this.switch_stable(Distribution::App, cx)),
                )
                .into_any_element(),
            )
        } else {
            Some(
                button(
                    "stable-to-phoenix",
                    "Switch to Phoenix",
                    ButtonStyle::Prominent,
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| this.switch_stable(Distribution::Phoenix, cx)),
                )
                .into_any_element(),
            )
        };

        let row = |label: &'static str, right: gpui::AnyElement| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .py(px(6.))
                .px(px(2.))
                .border_b_1()
                .border_color(theme.card)
                .child(div().text_color(theme.secondary).child(label))
                .child(right)
        };
        let value = |text: String| div().font_weight(gpui::FontWeight::MEDIUM).child(text).into_any_element();

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .w_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .w_full()
                    .px_4()
                    .py(px(14.))
                    .rounded_lg()
                    .bg(theme.card)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(title_color)
                                    .child(title),
                            )
                            .child(div().text_xs().text_color(theme.secondary).child(detail)),
                    )
                    .children(primary.map(|primary| div().flex_none().child(primary))),
            )
            .when(installed, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .border_t_1()
                        .border_color(theme.card)
                        .text_sm()
                        .child(row(
                            "Launcher starts",
                            value(if on_phoenix { "Discord Phoenix".into() } else { "Stable Discord".into() }),
                        ))
                        .when_some(self.stable.phoenix_host_patched, |this, host_patched| {
                            this.child(row(
                                "Phoenix host",
                                value(if host_patched { "Patched".into() } else { "Not patched".into() }),
                            ))
                        })
                        .child(row(
                            "Fenice patch",
                            value(if patched { "Applied".into() } else { "Not applied".into() }),
                        ))
                        .when(patched, |this| {
                            this.child(row(
                                "Patch",
                                small_button(
                                    "stable-unpatch",
                                    "Remove",
                                    ButtonStyle::Plain,
                                    !busy,
                                    theme,
                                    cx.listener(|this, _, _, cx| this.unpatch_stable(cx)),
                                )
                                .into_any_element(),
                            ))
                        }),
                )
            })
    }

    fn render_ipa_tab(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();
        let working = matches!(self.phase, Phase::Working { .. });
        let input_name = self
            .ipa_input
            .as_ref()
            .map(|path| path.file_name().unwrap_or_default().to_string_lossy().into_owned());

        let (title, title_color, detail) = match (&self.phase, &input_name) {
            (Phase::Working { status, .. }, _) => ("Working…", theme.text, status.to_string()),
            (Phase::Finished(msg), _) => ("Patched", theme.success, msg.to_string()),
            (Phase::Failed(msg), _) => ("Failed", theme.failure, msg.to_string()),
            (_, None) => (
                "Patch a Discord IPA",
                theme.text,
                "Choose a decrypted stable Discord .ipa to unlock Phoenix.".to_owned(),
            ),
            (_, Some(_)) => (
                "Ready to patch",
                theme.text,
                "Patch PhoenixFatClient and save a new .ipa.".to_owned(),
            ),
        };

        // The primary action: cancel while working, else choose a file or patch the chosen one.
        let primary = if working {
            button(
                "ipa-cancel",
                "Cancel",
                ButtonStyle::Plain,
                self.cancel.is_some(),
                theme,
                cx.listener(|this, _, _, cx| this.cancel(cx)),
            )
            .into_any_element()
        } else if self.ipa_input.is_none() {
            button(
                "ipa-choose",
                "Choose IPA…",
                ButtonStyle::Prominent,
                !busy,
                theme,
                cx.listener(|this, _, _, cx| this.choose_ipa(cx)),
            )
            .into_any_element()
        } else {
            button(
                "ipa-patch",
                "Patch…",
                ButtonStyle::Prominent,
                !busy,
                theme,
                cx.listener(|this, _, _, cx| this.patch_ipa(cx)),
            )
            .into_any_element()
        };

        let progress_bar = match &self.phase {
            Phase::Working { fraction: Some(fraction), .. } => Some(
                div()
                    .relative()
                    .w_full()
                    .h(px(6.))
                    .rounded_full()
                    .bg(theme.track)
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .h_full()
                            .rounded_full()
                            .bg(theme.accent)
                            .w(relative(fraction.clamp(0., 1.))),
                    ),
            ),
            _ => None,
        };

        let row = |label: &'static str, right: gpui::AnyElement| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .w_full()
                .py(px(6.))
                .px(px(2.))
                .border_b_1()
                .border_color(theme.card)
                .child(div().flex_none().text_color(theme.secondary).child(label))
                .child(right)
        };
        let value = |text: String| div().font_weight(gpui::FontWeight::MEDIUM).child(text).into_any_element();

        let input_cell = div()
            .flex()
            .items_center()
            .justify_end()
            .gap_2()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(if input_name.is_some() { theme.text } else { theme.secondary })
                    .truncate()
                    .min_w_0()
                    .child(input_name.clone().unwrap_or_else(|| "None".into())),
            )
            .child(
                div().flex_none().child(small_button(
                    "ipa-change",
                    if input_name.is_some() { "Change…" } else { "Choose…" },
                    ButtonStyle::Plain,
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| this.choose_ipa(cx)),
                )),
            )
            .into_any_element();

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .w_full()
                    .px_4()
                    .py(px(14.))
                    .rounded_lg()
                    .bg(theme.card)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .w_full()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(title_color)
                                            .child(title),
                                    )
                                    .child(div().text_xs().text_color(theme.secondary).child(detail)),
                            )
                            .child(div().flex_none().child(primary)),
                    )
                    .children(progress_bar),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .border_t_1()
                    .border_color(theme.card)
                    .text_sm()
                    .child(row("IPA", input_cell))
                    .child(row("Patches", value("Phoenix access gate (arm64)".into())))
                    .when_some(self.ipa_output.as_ref(), |this, output| {
                        let name = output.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        this.child(row(
                            "Output",
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap_2()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .truncate()
                                        .min_w_0()
                                        .child(name),
                                )
                                .child(
                                    div().flex_none().child(small_button(
                                        "ipa-reveal",
                                        REVEAL_LABEL,
                                        ButtonStyle::Plain,
                                        true,
                                        theme,
                                        cx.listener(|this, _, _, cx| this.reveal_ipa_output(cx)),
                                    )),
                                )
                                .into_any_element(),
                        ))
                    }),
            )
    }

    fn render_self_update(&self, theme: Theme, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let release = cx.try_global::<FeniceUpdate>()?.0.clone()?;
        let label = if self.updating_self {
            "Updating…".to_owned()
        } else {
            format!("Fenice {} is available", release.version)
        };
        let enabled = !self.updating_self;
        Some(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .w_full()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(theme.card)
                .border_1()
                .border_color(theme.border)
                .child(div().text_xs().text_color(theme.text).child(label))
                .child(button(
                    "update-fenice",
                    "Update Fenice",
                    ButtonStyle::Plain,
                    enabled,
                    theme,
                    cx.listener(move |this, _, _, cx| this.update_fenice(release.clone(), cx)),
                ))
                .into_any_element(),
        )
    }

    fn render_actions(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();

        div()
            .flex()
            .items_center()
            .gap_2()
            .w_full()
            .pt_3()
            .border_t_1()
            .border_color(theme.card)
            .when(self.installed.is_some(), |this| {
                this.child(button(
                    "open",
                    "Open",
                    ButtonStyle::Plain,
                    !busy,
                    theme,
                    cx.listener(|this, _, _, cx| this.open(cx)),
                ))
                .child(button(
                    "reveal",
                    REVEAL_LABEL,
                    ButtonStyle::Plain,
                    true,
                    theme,
                    cx.listener(|this, _, _, cx| this.reveal(cx)),
                ))
            })
            .child(div().flex_1())
            .child(button(
                "check",
                "Check for Updates",
                ButtonStyle::Plain,
                !busy,
                theme,
                cx.listener(|this, _, _, cx| this.check_for_updates(cx)),
            ))
    }
}

impl Render for Fenice {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::for_appearance(window.appearance());
        div()
            .track_focus(&self.focus)
            .key_context("Fenice")
            .on_action(cx.listener(|this, _: &CheckForUpdates, _, cx| this.check_for_updates(cx)))
            .on_action(cx.listener(|this, _: &Install, _, cx| this.install(cx)))
            .size_full()
            .flex()
            .flex_col()
            .gap(px(14.))
            .p(px(24.))
            .bg(theme.background)
            .text_color(theme.text)
            .font_family(if cfg!(target_os = "macos") {
                ".SystemUIFont"
            } else if cfg!(target_os = "linux") {
                "sans-serif"
            } else {
                "Segoe UI"
            })
            .child(self.render_header(theme))
            .child(self.render_tabs(theme, cx))
            .when(self.active_tab == ActiveTab::Phoenix, |this| {
                this.child(self.render_status_card(theme, cx))
                    .child(self.render_phoenix_details(theme, cx))
            })
            .when(self.active_tab == ActiveTab::StableClient, |this| {
                this.child(self.render_stable_tab(theme, cx))
            })
            .when(self.active_tab == ActiveTab::Ipa, |this| {
                this.child(self.render_ipa_tab(theme, cx))
            })
            .child(div().flex_1())
            .children(self.render_self_update(theme, cx))
            .child(self.render_actions(theme, cx))
    }
}
