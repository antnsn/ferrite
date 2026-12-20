//! The native menus: the menu bar, the torrent context menu and the menu of
//! the menu-bar icon. Their items send actions to the view and the delegate
//! in `window.rs`.

use ferrite_ui::APP_NAME;
use ferrite_ui::view::Command;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{NSApplication, NSControlStateValueOn, NSEventModifierFlags, NSMenu, NSMenuDelegate, NSMenuItem};

use crate::native::ns;

/// What an item of the torrent context menu does.
#[derive(Clone, Copy)]
pub enum Choice {
    Command(Command),
    Details,
    Recheck,
}

#[derive(Clone, Copy)]
enum Entry {
    Item(&'static str, Choice),
    /// The submenu of categories.
    Category,
    Separator,
}

/// The torrent context menu. The tag of an item is its index here.
const TORRENT_MENU: [Entry; 13] = [
    Entry::Item("Resume", Choice::Command(Command::Resume)),
    Entry::Item("Pause", Choice::Command(Command::Pause)),
    Entry::Separator,
    Entry::Item("Details…", Choice::Details),
    Entry::Item("Open Destination Folder", Choice::Command(Command::OpenFolder)),
    Entry::Item("Select Files…", Choice::Command(Command::SelectFiles)),
    Entry::Category,
    Entry::Item("Check Files Again", Choice::Recheck),
    Entry::Separator,
    Entry::Item("Move to Top of Queue", Choice::Command(Command::QueueTop)),
    Entry::Item("Move to Bottom of Queue", Choice::Command(Command::QueueBottom)),
    Entry::Separator,
    Entry::Item("Remove…", Choice::Command(Command::Remove)),
];

/// What an item of the torrent context menu stands for.
pub fn choice_of(item: &NSMenuItem) -> Option<Choice> {
    match TORRENT_MENU.get(item.tag() as usize) {
        Some(Entry::Item(_, choice)) => Some(*choice),
        _ => None,
    }
}

/// The category an item of the Category submenu stands for; empty for "None".
pub fn category_of(item: &NSMenuItem) -> String {
    if item.tag() == 0 { String::new() } else { item.title().to_string() }
}

fn item(menu: &NSMenu, title: &str, action: Sel, key: &str) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(menu.mtm().alloc(), &ns(title), Some(action), &ns(key))
    };
    menu.addItem(&item);
    item
}

fn separator(menu: &NSMenu) {
    menu.addItem(&NSMenuItem::separatorItem(menu.mtm()));
}

fn submenu(bar: &NSMenu, title: &str) -> Retained<NSMenu> {
    let mtm = bar.mtm();
    let menu = NSMenu::initWithTitle(mtm.alloc(), &ns(title));
    let holder = NSMenuItem::new(mtm);
    // In the menu bar the submenu's own title shows; in a menu, the item's.
    holder.setTitle(&ns(title));
    holder.setSubmenu(Some(&menu));
    bar.addItem(&holder);
    menu
}

/// The menu bar. Its items have no target: each goes to whoever in the
/// responder chain implements its action, which is the view for the Edit
/// menu and the delegate or AppKit itself for the rest. `categories` is
/// asked to fill Torrent > Category each time it opens.
pub fn install(app: &NSApplication, categories: &ProtocolObject<dyn NSMenuDelegate>, mtm: MainThreadMarker) {
    let bar = NSMenu::new(mtm);

    let ferrite = submenu(&bar, APP_NAME);
    item(&ferrite, &format!("About {APP_NAME}"), sel!(showAbout:), "");
    separator(&ferrite);
    item(&ferrite, "Settings…", sel!(showSettings:), ",");
    separator(&ferrite);
    item(&ferrite, &format!("Hide {APP_NAME}"), sel!(hide:), "h");
    item(&ferrite, "Hide Others", sel!(hideOtherApplications:), "h")
        .setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Option);
    item(&ferrite, "Show All", sel!(unhideAllApplications:), "");
    separator(&ferrite);
    item(&ferrite, &format!("Quit {APP_NAME}"), sel!(terminate:), "q");

    let file = submenu(&bar, "File");
    item(&file, "Open Torrent…", sel!(openTorrent:), "o");
    item(&file, "Add Magnet Link from Clipboard", sel!(addMagnet:), "");
    separator(&file);
    item(&file, "Close Window", sel!(performClose:), "w");

    let edit = submenu(&bar, "Edit");
    item(&edit, "Cut", sel!(cut:), "x");
    item(&edit, "Copy", sel!(copy:), "c");
    item(&edit, "Paste", sel!(paste:), "v");
    item(&edit, "Select All", sel!(selectAll:), "a");
    separator(&edit);
    item(&edit, "Find", sel!(findTorrent:), "f");

    // What the context menu of the list has, where a Mac user looks first.
    let torrent = submenu(&bar, "Torrent");
    if let Some(submenu) = torrent_items(&torrent, None) {
        submenu.setDelegate(Some(categories));
    }

    let window = submenu(&bar, "Window");
    item(&window, "Minimize", sel!(performMiniaturize:), "m");
    item(&window, "Zoom", sel!(performZoom:), "");
    separator(&window);
    item(&window, "Bring All to Front", sel!(arrangeInFront:), "");

    app.setMainMenu(Some(&bar));
    app.setWindowsMenu(Some(&window));
}

/// The items of the torrent menu, which is the context menu of the list and
/// Torrent in the menu bar. With a `target` they go to it, without one to
/// whoever in the responder chain takes them. Returns the Category submenu,
/// still empty.
fn torrent_items(menu: &NSMenu, target: Option<&AnyObject>) -> Option<Retained<NSMenu>> {
    let mut categories = None;
    for (tag, entry) in TORRENT_MENU.iter().enumerate() {
        match entry {
            Entry::Item(title, _) => {
                let item = item(menu, title, sel!(torrentCommand:), "");
                item.setTag(tag as isize);
                unsafe { item.setTarget(target) };
            }
            Entry::Category => categories = Some(submenu(menu, "Category")),
            Entry::Separator => separator(menu),
        }
    }
    categories
}

/// Fill a Category submenu: "None", then the categories there are. `current`
/// is the category of the selection, if all of it has the same one, and
/// gets the tick. The items send `torrentCategory:`.
pub fn fill_categories(menu: &NSMenu, target: Option<&AnyObject>, categories: &[String], current: Option<&str>) {
    menu.removeAllItems();
    // Tag 0 is "no category"; the others are named by their title.
    let names = std::iter::once("").chain(categories.iter().map(String::as_str));
    for (i, name) in names.enumerate() {
        let item = item(menu, if i == 0 { "None" } else { name }, sel!(torrentCategory:), "");
        item.setTag(i.min(1) as isize);
        unsafe { item.setTarget(target) };
        if current == Some(name) {
            item.setState(NSControlStateValueOn);
        }
        if i == 0 && !categories.is_empty() {
            separator(menu);
        }
    }
}

/// The context menu of the torrent list; `target` receives `torrentCommand:`
/// and `torrentCategory:`.
pub fn torrent_menu(target: &AnyObject, categories: &[String], current: Option<&str>, mtm: MainThreadMarker) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    if let Some(submenu) = torrent_items(&menu, Some(target)) {
        fill_categories(&submenu, Some(target), categories, current);
    }
    menu
}

/// The menu of the menu-bar icon; `target` is the delegate.
pub fn status_menu(target: &AnyObject, mtm: MainThreadMarker) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    for (title, action) in [
        (format!("Open {APP_NAME}"), Some(sel!(showMainWindow:))),
        (String::new(), None),
        ("Pause All".into(), Some(sel!(pauseAll:))),
        ("Resume All".into(), Some(sel!(resumeAll:))),
    ] {
        match action {
            Some(action) => unsafe { item(&menu, &title, action, "").setTarget(Some(target)) },
            None => separator(&menu),
        }
    }
    separator(&menu);
    item(&menu, &format!("Quit {APP_NAME}"), sel!(terminate:), "");
    menu
}
