//! Menu bar (macOS) / system tray (Windows & Linux) integration.

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub enum TrayAction {
    Open,
    CheckForUpdates,
    Quit,
}

pub struct Tray {
    _tray: TrayIcon,
    status: MenuItem,
    open_id: MenuId,
    check_id: MenuId,
    quit_id: MenuId,
}

impl Tray {
    pub fn new() -> anyhow::Result<Self> {
        let status = MenuItem::new("Checking for updates…", false, None);
        let open = MenuItem::new("Open Fenice", true, None);
        let check = MenuItem::new("Check for Updates", true, None);
        let quit = MenuItem::new("Quit Fenice", true, None);

        let open_id = open.id().clone();
        let check_id = check.id().clone();
        let quit_id = quit.id().clone();

        let menu = Menu::new();
        menu.append(&status)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&open)?;
        menu.append(&check)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&quit)?;

        let icon = load_icon()?;
        let builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Fenice")
            .with_icon(icon);
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_as_template(true);
        let tray = builder.build()?;

        Ok(Self {
            _tray: tray,
            status,
            open_id,
            check_id,
            quit_id,
        })
    }

    pub fn set_status(&self, text: &str) {
        self.status.set_text(text);
    }

    pub fn poll_action(&self) -> Option<TrayAction> {
        if let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.open_id {
                return Some(TrayAction::Open);
            }
            if event.id == self.check_id {
                return Some(TrayAction::CheckForUpdates);
            }
            if event.id == self.quit_id {
                return Some(TrayAction::Quit);
            }
        }
        if let Ok(TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }) = TrayIconEvent::receiver().try_recv()
        {
            #[cfg(not(target_os = "macos"))]
            return Some(TrayAction::Open);
        }
        None
    }
}

fn load_icon() -> anyhow::Result<Icon> {
    let decoded = image::load_from_memory(include_bytes!("../assets/tray-icon.png"))?;
    let rgba = decoded.into_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(Icon::from_rgba(rgba.into_raw(), width, height)?)
}
