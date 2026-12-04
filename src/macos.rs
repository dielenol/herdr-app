use gpui::*;
use herdr_shell::action::ShellAction;

actions!(herdr, [Quit, Hide, HideOthers, ShowAll, Settings]);

pub fn init(cx: &mut App, language: &str) {
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &Settings, _| crate::mods::request(crate::mods::Request::Run { name: "app.settings".into(), args: serde_json::Value::Null }));
    install_menus(cx, language);
}

pub fn action(name: &str) -> Option<Box<dyn Action>> {
    match name {
        "app.quit" => Some(Box::new(Quit)),
        "app.hide" => Some(Box::new(Hide)),
        "app.hide_others" => Some(Box::new(HideOthers)),
        "app.show_all" => Some(Box::new(ShowAll)),
        "app.settings" => Some(Box::new(Settings)),
        _ => None,
    }
}

/// Builds the menu bar again. macOS takes each item's key from the keymap
/// when the bar is built, so this runs after keys.json loads, and when the
/// layouts, the shown layout, or the language change.
pub fn refresh_menus(cx: &mut App) {
    install_menus(cx, &crate::settings::get().language);
}

fn install_menus(cx: &mut App, language: &str) {
    let shown = crate::mods::shared("layout").and_then(|v| v.as_str().map(str::to_owned));
    cx.set_menus(menus(&crate::window::layout_names(), shown.as_deref(), language));
}

/// An item that runs a command as keys.json names it (`pane.split:right`).
/// It is the same action as the key's, so the item shows the person's key.
fn command(title: impl Into<SharedString>, command: &str) -> MenuItem {
    MenuItem::Action {
        name: title.into(),
        action: action(command).unwrap_or_else(|| Box::new(ShellAction::new(command.to_owned()))),
        os_action: None,
        checked: false,
        disabled: false,
    }
}

/// Menu items keep the terminal command's shortcut, but editing belongs to
/// a focused control that handles editing. Other focus keeps the terminal fallback.
pub fn dispatch_edit(action: &ShellAction, terminal_focused: bool, window: &mut Window, cx: &mut App) -> bool {
    if terminal_focused {
        return false;
    }
    let action: Box<dyn Action> = match action.id() {
        "terminal.copy" => Box::new(gpui_base::input::Copy),
        "terminal.paste" => Box::new(gpui_base::input::Paste),
        _ => return false,
    };
    if !window.is_action_available(action.as_ref(), cx) {
        return false;
    }
    window.dispatch_action(action, cx);
    true
}

pub(crate) fn menus(layouts: &[String], shown: Option<&str>, language: &str) -> Vec<Menu> {
    let language = crate::i18n::normalize(language);
    let label = |title: &'static str| crate::i18n::native_menu_label(language, title);
    let item = |title, id| command(label(title), id);
    let layout_items = layouts
        .iter()
        .map(|name| {
            let title = match name.as_str() {
                "main" | "terminals" | "win98" => crate::i18n::native_menu_label(language, name),
                custom => custom,
            };
            command(title.to_owned(), &format!("layout.switch:{name}")).checked(Some(name.as_str()) == shown)
        })
        .chain([MenuItem::separator(), item("Next Layout", "layout.switch")]);
    vec![
        Menu::new("Herdr").items([
            item("What's New", "app.whats_new"),
            item("Check for Updates…", "app.settings:updates"),
            MenuItem::separator(),
            item("Settings…", "app.settings"),
            MenuItem::separator(),
            MenuItem::os_submenu(label("Services"), SystemMenuType::Services),
            MenuItem::separator(),
            item("Hide Herdr", "app.hide"),
            item("Hide Others", "app.hide_others"),
            item("Show All", "app.show_all"),
            MenuItem::separator(),
            item("Quit Herdr", "app.quit"),
        ]),
        Menu::new(label("File")).items([
            item("New Tab", "tab.new"),
            item("New Space", "space.new"),
            MenuItem::separator(),
            item("Split Right", "pane.split:right"),
            item("Split Down", "pane.split:down"),
            MenuItem::separator(),
            item("Rename Tab…", "tab.rename"),
            item("Rename Space…", "space.rename"),
            MenuItem::separator(),
            item("Close Pane", "pane.close"),
            item("Close Tab", "tab.close"),
            item("Close Space", "space.close"),
        ]),
        Menu::new(label("Edit")).items([
            MenuItem::os_action(label("Copy"), ShellAction::new("terminal.copy"), OsAction::Copy),
            MenuItem::os_action(label("Paste"), ShellAction::new("terminal.paste"), OsAction::Paste),
            MenuItem::separator(),
            item("Find…", "terminal.search"),
        ]),
        Menu::new(label("View")).items([
            MenuItem::submenu(Menu::new(label("Layout")).items(layout_items)),
            item("Toggle Sidebar", "layout.toggle:sidebar"),
            item("Zoom Pane", "pane.zoom"),
            MenuItem::separator(),
            item("Actual Size", "app.zoom_reset"),
            item("Zoom In", "app.zoom_in"),
            item("Zoom Out", "app.zoom_out"),
            MenuItem::separator(),
            item("Command Palette…", "app.palette"),
        ]),
        Menu::new(label("Window")).role(MenuRole::Window).items([
            item("Minimize", "window.minimize"),
            item("Zoom", "window.maximize"),
            MenuItem::separator(),
            item("Go to Tab…", "mod.open:picker"),
            item("Next Tab", "tab.next"),
            item("Previous Tab", "tab.prev"),
            item("Next Space", "space.next"),
            item("Previous Space", "space.prev"),
            item("Next Agent", "agent.next"),
            item("Previous Agent", "agent.prev"),
        ]),
        Menu::new(label("Help")).role(MenuRole::Help).items([
            item("Keyboard Shortcuts", "app.help"),
            item("Welcome to Herdr", "app.welcome"),
            MenuItem::separator(),
            item("Send Feedback…", "app.feedback"),
        ]),
    ]
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui's `test` attribute would replace the standard one.
    use super::{ShellAction, menus};
    use gpui::{Action, Keymap, Menu, MenuItem, MenuRole, OsAction, SystemMenuType};

    fn actions(items: &[MenuItem], out: &mut Vec<(String, Box<dyn Action>)>) {
        for item in items {
            match item {
                MenuItem::Action { name, action, .. } => out.push((name.to_string(), action.boxed_clone())),
                MenuItem::Submenu(menu) => actions(&menu.items, out),
                _ => {}
            }
        }
    }

    fn all(menus: &[Menu]) -> Vec<(String, Box<dyn Action>)> {
        let mut out = Vec::new();
        for menu in menus {
            actions(&menu.items, &mut out);
        }
        out
    }

    /// A renamed command would leave an item that does nothing.
    #[test]
    fn every_menu_item_runs_a_command() {
        let menus = menus(&["main".into(), "terminals".into()], Some("main"), "en");
        for (title, action) in all(&menus) {
            let Some(shell) = action.as_any().downcast_ref::<ShellAction>() else { continue };
            let (name, value) = shell.id().split_once(':').map_or((shell.id(), None), |(n, v)| (n, Some(v)));
            let c = crate::commands::find(name).unwrap_or_else(|| panic!("{title}: no command {name:?}"));
            if let Some(v) = value {
                assert!(!crate::commands::shorthand(c, v).is_null(), "{title}: {name} takes no {v:?}");
            }
        }
        assert!(menus.iter().any(|m| m.name == "Window"));
    }

    #[test]
    fn korean_menus_keep_actions_and_native_roles() {
        let layouts = ["File".into()];
        let korean = menus(&layouts, Some("File"), "ko");
        let english = menus(&layouts, Some("File"), "en");
        let titles = korean.iter().map(|menu| menu.name.as_ref()).collect::<Vec<_>>();
        assert_eq!(titles, ["Herdr", "파일", "편집", "보기", "창", "도움말"]);
        assert_eq!(korean[4].role, Some(MenuRole::Window));
        assert_eq!(korean[5].role, Some(MenuRole::Help));
        assert!(korean[0].items.iter().any(|item| matches!(
            item,
            MenuItem::SystemMenu(menu) if menu.name == "서비스" && menu.menu_type == SystemMenuType::Services
        )));
        assert!(matches!(
            &korean[2].items[0],
            MenuItem::Action { name, os_action: Some(OsAction::Copy), .. } if name.as_ref() == "복사"
        ));
        let MenuItem::Submenu(layout_menu) = &korean[3].items[0] else {
            panic!("View starts with Layout")
        };
        assert_eq!(layout_menu.name.as_ref(), "레이아웃");
        assert!(matches!(
            &layout_menu.items[0],
            MenuItem::Action { name, checked: true, .. } if name.as_ref() == "File"
        ));

        let original_actions = all(&english);
        let translated_actions = all(&korean);
        assert_eq!(translated_actions.len(), original_actions.len());
        for ((original, action), (translated, localized_action)) in original_actions.iter().zip(&translated_actions) {
            if original != "File" {
                assert_ne!(translated, original, "missing Korean menu label");
            }
            assert!(action.partial_eq(localized_action.as_ref()), "{translated} changed its action");
        }
    }

    /// Items show the key the keymap binds to the same command.
    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn menu_items_show_the_shipped_keys(cx: &mut gpui::TestAppContext) {
        let keymap = Keymap::new(cx.read(|cx| crate::keys::parse(crate::keys::DEFAULTS, cx)).unwrap());
        let menus = menus(&[], None, "en");
        let items = all(&menus);
        let key = |title: &str| {
            let (_, action) = items.iter().find(|(t, _)| t == title).unwrap();
            keymap.bindings_for_action(action.as_ref()).next().map(|b| b.keystrokes()[0].unparse(gpui::OperatingSystem::Mac))
        };
        assert_eq!(key("New Tab").as_deref(), Some("cmd-t"));
        assert_eq!(key("Split Right").as_deref(), Some("cmd-d"));
        assert_eq!(key("Settings…").as_deref(), Some("cmd-,"));
        assert_eq!(key("Quit Herdr").as_deref(), Some("cmd-q"));
        assert_eq!(key("Copy").as_deref(), Some("cmd-c"));
        assert_eq!(key("Toggle Sidebar").as_deref(), Some("cmd-b"));
        assert_eq!(key("Minimize").as_deref(), Some("cmd-m"));
    }

    #[gpui::test]
    fn clipboard_items_show_personal_keys(cx: &mut gpui::TestAppContext) {
        let keymap = Keymap::new(cx.read(|cx| crate::keys::parse(r#"{"global":{"cmd-alt-c":"terminal.copy","cmd-alt-v":"terminal.paste"}}"#, cx)).unwrap());
        let items = all(&menus(&[], None, "en"));
        for (title, shortcut) in [("Copy", "cmd-alt-c"), ("Paste", "cmd-alt-v")] {
            let (_, action) = items.iter().find(|(name, _)| name == title).unwrap();
            assert_eq!(keymap.bindings_for_action(action.as_ref()).next().unwrap().keystrokes()[0], gpui::KeyBinding::new(shortcut, gpui::NoAction, None).keystrokes()[0]);
        }
    }

    #[test]
    fn the_layout_menu_marks_the_shown_layout() {
        let menus = menus(&["main".into(), "terminals".into()], Some("terminals"), "en");
        let view = menus.iter().find(|m| m.name == "View").unwrap();
        let Some(MenuItem::Submenu(layouts)) = view.items.first() else { panic!("View starts with Layout") };
        let checked: Vec<String> = layouts
            .items
            .iter()
            .filter_map(|i| match i {
                MenuItem::Action { name, checked: true, .. } => Some(name.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(checked, ["terminals"]);
    }

    #[test]
    fn korean_layout_labels_keep_the_underlying_layout_ids() {
        let names = ["main", "terminals", "win98", "My Layout"].map(str::to_owned);
        let korean = menus(&names, Some("terminals"), "ko");
        let MenuItem::Submenu(submenu) = &korean[3].items[0] else { panic!("layout menu") };
        for (index, expected) in ["Herdr (기본)", "터미널", "Herdr 98", "My Layout"].iter().enumerate() {
            let MenuItem::Action { name, action, checked, .. } = &submenu.items[index] else { panic!("layout item") };
            assert_eq!(name.as_ref(), *expected);
            assert_eq!(*checked, index == 1);
            assert_eq!(action.as_any().downcast_ref::<ShellAction>().unwrap().id(), format!("layout.switch:{}", names[index]));
        }
    }
}
