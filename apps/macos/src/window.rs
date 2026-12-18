//! The AppKit classes of the shell: the window, the view the GPU surface
//! lives in, and the delegate that receives application, window and menu
//! events. They hold no state of their own; every method hands over to
//! `app.rs`.

use ferrite_ui::view::{Command, Key, Modifiers, MouseButton};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationDelegate, NSBackingStoreType, NSDragOperation, NSDraggingDestination, NSDraggingInfo,
    NSEvent, NSEventModifierFlags, NSMenu, NSMenuDelegate, NSMenuItem, NSMenuItemValidation, NSPasteboardTypeFileURL, NSResponder,
    NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSNotification, NSPoint, NSRect, NSSize, NSTimer, NSURL};

use crate::menu::{self, Choice};
use crate::{app, native};

/// The height of a table row: how far one line of a scroll wheel goes, and
/// how many points of a trackpad swipe make a line.
const POINTS_PER_LINE: f32 = 38.0;

/// Virtual key codes (`kVK_*` in Carbon's `Events.h`).
mod key_code {
    pub const RETURN: u16 = 36;
    pub const TAB: u16 = 48;
    pub const DELETE: u16 = 51;
    pub const ESCAPE: u16 = 53;
    pub const KEYPAD_ENTER: u16 = 76;
    pub const HOME: u16 = 115;
    pub const PAGE_UP: u16 = 116;
    pub const FORWARD_DELETE: u16 = 117;
    pub const END: u16 = 119;
    pub const PAGE_DOWN: u16 = 121;
    pub const DOWN: u16 = 125;
    pub const UP: u16 = 126;
}

/// Command is to macOS what Control is elsewhere.
fn modifiers(event: &NSEvent) -> Modifiers {
    let flags = event.modifierFlags();
    Modifiers { ctrl: flags.contains(NSEventModifierFlags::Command), shift: flags.contains(NSEventModifierFlags::Shift) }
}

/// What typing or pasting may put in a text field: no control characters,
/// and none of the private code points AppKit reports function keys as.
fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() && !('\u{F700}'..='\u{F8FF}').contains(c)).collect()
}

define_class!(
    // SAFETY: `NSView` may be subclassed, and `ContentView` has no `Drop`.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FerriteContentView"]
    pub struct ContentView;

    impl ContentView {
        /// The origin at the top left, as in the view's logical pixels.
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        /// The click that brings the window forward also counts as a click.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        /// The GPU paints every pixel; AppKit need not keep a bitmap of the
        /// view to draw into.
        #[unsafe(method(wantsUpdateLayer))]
        fn wants_update_layer(&self) -> bool {
            true
        }

        #[unsafe(method(updateLayer))]
        fn update_layer(&self) {
            app::paint();
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            app::resized();
        }

        /// The window moved to a display of another pixel density.
        #[unsafe(method(viewDidChangeBackingProperties))]
        fn view_did_change_backing_properties(&self) {
            let _: () = unsafe { msg_send![super(self), viewDidChangeBackingProperties] };
            app::resized();
        }

        /// The system went light or dark.
        #[unsafe(method(viewDidChangeEffectiveAppearance))]
        fn view_did_change_effective_appearance(&self) {
            app::apply_theme();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            // Control-click is the secondary click.
            let control = event.modifierFlags().contains(NSEventModifierFlags::Control);
            self.press(event, if control { MouseButton::Right } else { MouseButton::Left });
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.press(event, MouseButton::Right);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let (x, y) = self.point(event);
            app::act(|view| view.mouse_up(x, y));
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let (x, y) = self.point(event);
            app::input(|view| view.mouse_move(x, y));
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let (x, y) = self.point(event);
            app::input(|view| view.mouse_move(x, y));
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            // A drag that leaves the window is still a drag; the view only
            // forgets the pointer once the button is up.
            if NSEvent::pressedMouseButtons() & 1 == 0 {
                app::input(|view| view.mouse_leave());
            }
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            // Positive is towards the top of the content, for both kinds of
            // device. A trackpad reports points, a wheel reports lines.
            let up = event.scrollingDeltaY() as f32;
            let lines = if event.hasPreciseScrollingDeltas() { up / POINTS_PER_LINE } else { up };
            app::input(|view| view.wheel(-lines));
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let flags = event.modifierFlags();
            let command = flags.contains(NSEventModifierFlags::Command);
            let code = event.keyCode();
            let mut mods = modifiers(event);
            let key = match code {
                // A laptop has no Home and End keys: Command with an arrow
                // stands in for them.
                key_code::UP | key_code::DOWN if command => {
                    mods.ctrl = false;
                    Some(if code == key_code::UP { Key::Home } else { Key::End })
                }
                key_code::UP => Some(Key::Up),
                key_code::DOWN => Some(Key::Down),
                key_code::PAGE_UP => Some(Key::PageUp),
                key_code::PAGE_DOWN => Some(Key::PageDown),
                key_code::HOME => Some(Key::Home),
                key_code::END => Some(Key::End),
                key_code::ESCAPE => Some(Key::Escape),
                key_code::RETURN | key_code::KEYPAD_ENTER => Some(Key::Enter),
                key_code::DELETE => Some(Key::Backspace),
                key_code::TAB => Some(Key::Tab),
                _ => None,
            };
            let (covered, typing) = app::input_state();
            // The Delete key is Backspace in a text field; in the list it
            // removes, as its forward twin does.
            if matches!(code, key_code::DELETE | key_code::FORWARD_DELETE) && !covered && !typing {
                app::command(Command::Remove);
            } else if let Some(key) = key {
                app::act(|view| view.key(key, mods));
            } else if typing && !command && !flags.contains(NSEventModifierFlags::Control) {
                let text = printable(&event.characters().map(|s| s.to_string()).unwrap_or_default());
                if !text.is_empty() {
                    app::input(|view| view.text_input(&text));
                }
            }
        }

        /// Edit > Paste: into the text field being edited, or else as a
        /// magnet link to add.
        #[unsafe(method(paste:))]
        fn paste(&self, _sender: Option<&AnyObject>) {
            let (covered, typing) = app::input_state();
            if typing {
                let text = printable(&native::clipboard_text().unwrap_or_default());
                app::input(|view| view.text_input(&text));
            } else if !covered {
                app::command(Command::AddMagnet);
            }
        }

        /// Edit > Select All: every torrent. In a text field it is not
        /// that, and there is nothing there to select.
        #[unsafe(method(selectAll:))]
        fn select_all(&self, _sender: Option<&AnyObject>) {
            if !app::input_state().1 {
                app::act(|view| view.key(Key::SelectAll, Modifiers { ctrl: true, shift: false }));
            }
        }
    }

    unsafe impl NSObjectProtocol for ContentView {}

    // Files dropped on the window.
    unsafe impl NSDraggingDestination for ContentView {
        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, _sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            NSDragOperation::Copy
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag_operation(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            let files = native::file_paths(&sender.draggingPasteboard());
            let any = !files.is_empty();
            // Not from in here: the add dialog or an error would hold up
            // the Finder, which waits for the drop to be answered.
            app::add_later(files);
            any
        }
    }
);

impl ContentView {
    pub fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        // AppKit reports pointer movement only inside a tracking area.
        // `InVisibleRect` keeps this one the size of the view.
        let options = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::MouseMoved
            | NSTrackingAreaOptions::ActiveInActiveApp
            | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(mtm.alloc(), NSRect::ZERO, options, Some(&this), None)
        };
        this.addTrackingArea(&area);
        this.registerForDraggedTypes(&NSArray::from_slice(&[unsafe { NSPasteboardTypeFileURL }]));
        this
    }

    /// Where an event happened, in logical pixels from the top left.
    fn point(&self, event: &NSEvent) -> (f32, f32) {
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        (p.x as f32, p.y as f32)
    }

    fn press(&self, event: &NSEvent, button: MouseButton) {
        let (x, y) = self.point(event);
        let mods = modifiers(event);
        let double = button == MouseButton::Left && event.clickCount() % 2 == 0;
        app::act(|view| view.mouse_down(x, y, button, mods, double));
    }
}

define_class!(
    // SAFETY: `NSWindow` may be subclassed, and `MainWindow` has no `Drop`.
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FerriteWindow"]
    pub struct MainWindow;

    impl MainWindow {
        /// With "minimize to tray" on, the window goes to the menu-bar icon
        /// instead of the Dock.
        #[unsafe(method(miniaturize:))]
        fn miniaturize(&self, sender: Option<&AnyObject>) {
            if app::minimize_hides() {
                app::hide_window();
            } else {
                let _: () = unsafe { msg_send![super(self), miniaturize: sender] };
            }
        }
    }

    unsafe impl NSObjectProtocol for MainWindow {}
);

impl MainWindow {
    /// A standard window whose content is `content` in size.
    pub fn new(mtm: MainThreadMarker, content: NSSize) -> Retained<Self> {
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        let this = Self::alloc(mtm).set_ivars(());
        let this: Retained<Self> = unsafe {
            msg_send![
                super(this),
                initWithContentRect: NSRect::new(NSPoint::ZERO, content),
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        };
        // The shell holds the window; AppKit must not free it on close.
        unsafe { this.setReleasedWhenClosed(false) };
        this
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `Delegate` has
    // no `Drop`.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "FerriteDelegate"]
    pub struct Delegate;

    impl Delegate {
        /// The refresh timer.
        #[unsafe(method(tick:))]
        fn tick(&self, _timer: &NSTimer) {
            app::tick();
        }

        /// A second launch asks the running Ferrite to come forward.
        #[unsafe(method(showRequested:))]
        fn show_requested(&self, _notification: &NSNotification) {
            app::restore_window();
        }

        /// Sources that arrived at a moment when they could not be added.
        #[unsafe(method(addDeferred:))]
        fn add_deferred(&self, _argument: Option<&AnyObject>) {
            app::add_deferred();
        }

        /// File > Open Torrent…
        #[unsafe(method(openTorrent:))]
        fn open_torrent(&self, _sender: Option<&AnyObject>) {
            app::command(Command::AddTorrent);
        }

        /// File > Add Magnet Link from Clipboard.
        #[unsafe(method(addMagnet:))]
        fn add_magnet(&self, _sender: Option<&AnyObject>) {
            app::command(Command::AddMagnet);
        }

        /// Ferrite > Settings…
        #[unsafe(method(showSettings:))]
        fn show_settings(&self, _sender: Option<&AnyObject>) {
            app::show_settings();
        }

        /// The menu-bar icon's "Open Ferrite".
        #[unsafe(method(showMainWindow:))]
        fn show_main_window(&self, _sender: Option<&AnyObject>) {
            app::restore_window();
        }

        #[unsafe(method(pauseAll:))]
        fn pause_all(&self, _sender: Option<&AnyObject>) {
            app::set_all_paused(true);
        }

        #[unsafe(method(resumeAll:))]
        fn resume_all(&self, _sender: Option<&AnyObject>) {
            app::set_all_paused(false);
        }

        /// Edit > Find.
        #[unsafe(method(findTorrent:))]
        fn find_torrent(&self, _sender: Option<&AnyObject>) {
            app::focus_search();
        }

        /// An item of the torrent context menu.
        #[unsafe(method(torrentCommand:))]
        fn torrent_command(&self, sender: &NSMenuItem) {
            match menu::choice_of(sender) {
                Some(Choice::Command(command)) => app::command(command),
                Some(Choice::Details) => app::show_details(),
                Some(Choice::Recheck) => app::recheck(),
                None => {}
            }
        }

        /// An item of the context menu's Category submenu.
        #[unsafe(method(torrentCategory:))]
        fn torrent_category(&self, sender: &NSMenuItem) {
            app::set_category(&menu::category_of(sender));
        }
    }

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSApplicationDelegate for Delegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn application_did_finish_launching(&self, _notification: &NSNotification) {
            app::launched();
        }

        /// A torrent file opened from the Finder, or a magnet link from a
        /// browser (see `Info.plist`).
        #[unsafe(method(application:openURLs:))]
        fn application_open_urls(&self, _application: &NSApplication, urls: &NSArray<NSURL>) {
            app::add_later(urls.to_vec().iter().filter_map(|url| native::source_of(url)).collect());
        }

        /// A click on the Dock icon brings back a window that was hidden.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn application_should_handle_reopen(&self, _sender: &NSApplication, _has_visible_windows: bool) -> bool {
            app::restore_window();
            false
        }

        /// Not AppKit's way of quitting with the window: to it a window
        /// hidden behind the menu-bar icon is a closed one. `windowWillClose:`
        /// quits instead.
        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn application_should_terminate_after_last_window_closed(&self, _sender: &NSApplication) -> bool {
            false
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn application_will_terminate(&self, _notification: &NSNotification) {
            app::shutdown();
        }
    }

    unsafe impl NSWindowDelegate for Delegate {
        /// With "close to tray" on, closing hides the window.
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            let hides = app::close_hides();
            if hides {
                app::hide_window();
            }
            !hides
        }

        /// Ferrite is its window: closing it quits.
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            app::quit();
        }

        /// The window came into view, or went out of it.
        #[unsafe(method(windowDidChangeOcclusionState:))]
        fn window_did_change_occlusion_state(&self, _notification: &NSNotification) {
            app::uncovered();
        }
    }

    unsafe impl NSMenuItemValidation for Delegate {
        /// Adding and searching are not offered while the settings, a panel
        /// or a dialog cover the list, as the toolbar is not there then
        /// either. What acts on torrents also wants one selected: disabled,
        /// not hidden.
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &NSMenuItem) -> bool {
            let action = item.action();
            let is = |selector| action == Some(selector);
            let covered = app::input_state().0;
            if is(sel!(torrentCommand:)) || is(sel!(torrentCategory:)) {
                !covered && app::has_selection()
            } else if is(sel!(openTorrent:)) || is(sel!(addMagnet:)) || is(sel!(findTorrent:)) {
                !covered
            } else {
                true
            }
        }
    }

    unsafe impl NSMenuDelegate for Delegate {
        /// Torrent > Category in the menu bar is about to open.
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            app::fill_category_menu(menu);
        }
    }
);

impl Delegate {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}
