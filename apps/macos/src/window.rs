//! The AppKit classes of the shell: the window, the view the GPU surface
//! lives in, and the delegate that receives application, window and menu
//! events. They hold no state of their own, but for what the text input
//! system says about a key; every method hands over to `app.rs`.

use std::cell::Cell;

use ferrite_ui::view::{Command, Key, Modifiers, MouseButton};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationDelegate, NSBackingStoreType, NSDragOperation, NSDraggingDestination, NSDraggingInfo,
    NSEvent, NSEventModifierFlags, NSMenu, NSMenuDelegate, NSMenuItem, NSMenuItemValidation, NSPasteboardTypeFileURL, NSResponder,
    NSTextInputClient, NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSNotFound, NSNotification, NSPoint, NSRange, NSRect, NSSize, NSString, NSTimer, NSURL,
};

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
    pub const LEFT: u16 = 123;
    pub const RIGHT: u16 = 124;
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

/// The text input system hands text over as an `NSString` or as an
/// `NSAttributedString`.
fn plain(text: &AnyObject) -> String {
    if let Some(text) = text.downcast_ref::<NSAttributedString>() {
        text.string().to_string()
    } else {
        text.downcast_ref::<NSString>().map(|text| text.to_string()).unwrap_or_default()
    }
}

/// "No range", in the text input system's terms.
fn no_range() -> NSRange {
    NSRange::new(NSNotFound as usize, 0)
}

/// What the text input system did with the key it was handed.
#[derive(Default)]
pub struct TextInput {
    /// It took the key as text: typed it, or keeps it to compose with the
    /// next one.
    text: Cell<bool>,
    /// It gave the key back as a command: a key for the view after all.
    command: Cell<bool>,
    /// How much text is being composed, in UTF-16 units: a dead key that
    /// waits for its letter, or what an input method has so far.
    composing: Cell<usize>,
}

define_class!(
    // SAFETY: `NSView` may be subclassed, and `ContentView` has no `Drop`.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FerriteContentView"]
    #[ivars = TextInput]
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
            let (covered, typing) = app::input_state();
            // In a text field the text input system has the key first. It
            // knows the dead keys of the keyboard layout (on many layouts
            // `~`, `^` and the accents are typed with one), the accent popup
            // and the input methods, and answers through `NSTextInputClient`
            // below, before `handleEvent` returns.
            let mut text = typing && !command && !flags.contains(NSEventModifierFlags::Control);
            if text {
                let said = self.ivars();
                said.text.set(false);
                said.command.set(false);
                let taken = self.inputContext().is_some_and(|context| context.handleEvent(event));
                if said.command.get() {
                    text = false;
                } else if said.text.get() || taken {
                    return;
                }
                // Otherwise it was not listening, and the characters of the
                // event itself are what there is.
            }
            let code = event.keyCode();
            let mut mods = modifiers(event);
            let option = flags.contains(NSEventModifierFlags::Option);
            let deletes = matches!(code, key_code::DELETE | key_code::FORWARD_DELETE);
            if typing && command && deletes {
                // Command with Delete takes the line up to the caret, with
                // its forward twin the rest of it. With text selected, that.
                let (to, delete) =
                    if code == key_code::DELETE { (Key::Home, Key::Backspace) } else { (Key::End, Key::Delete) };
                app::act(|view| {
                    if view.selected_text().is_none() {
                        view.key(to, Modifiers { ctrl: false, shift: true });
                    }
                    view.key(delete, Modifiers { ctrl: false, shift: false })
                });
                return;
            }
            let key = match code {
                // In a text field the arrows move the caret: by word with
                // Option, which is the view's Control there, and to the
                // start or the end of the line with Command.
                key_code::LEFT | key_code::RIGHT if typing => {
                    mods.ctrl = option && !command;
                    Some(match (command, code == key_code::LEFT) {
                        (true, true) => Key::Home,
                        (true, false) => Key::End,
                        (false, true) => Key::Left,
                        (false, false) => Key::Right,
                    })
                }
                // And the Delete key deletes backwards, its forward twin
                // forwards; a word with Option.
                key_code::DELETE | key_code::FORWARD_DELETE if typing => {
                    mods.ctrl = option;
                    Some(if code == key_code::DELETE { Key::Backspace } else { Key::Delete })
                }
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
            // In the list both Delete keys remove.
            if deletes && !covered && !typing {
                app::command(Command::Remove);
            } else if let Some(key) = key {
                app::act(|view| view.key(key, mods));
            } else if text {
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

        /// Edit > Cut and Edit > Copy: the text selected in a text field.
        #[unsafe(method(cut:))]
        fn cut(&self, _sender: Option<&AnyObject>) {
            app::cut_text();
        }

        #[unsafe(method(copy:))]
        fn copy(&self, _sender: Option<&AnyObject>) {
            app::copy_text();
        }

        /// Edit > Select All: the text of the field being edited, or else
        /// every torrent. The view knows which.
        #[unsafe(method(selectAll:))]
        fn select_all(&self, _sender: Option<&AnyObject>) {
            app::act(|view| view.key(Key::SelectAll, Modifiers { ctrl: true, shift: false }));
        }
    }

    unsafe impl NSObjectProtocol for ContentView {}

    unsafe impl NSMenuItemValidation for ContentView {
        /// The Edit menu. Cut and Copy want selected text; Paste wants a
        /// text field, or the list to add a magnet link to.
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &NSMenuItem) -> bool {
            let action = item.action();
            let is = |selector| action == Some(selector);
            if is(sel!(cut:)) || is(sel!(copy:)) {
                app::text_selected()
            } else if is(sel!(paste:)) {
                let (covered, typing) = app::input_state();
                typing || !covered
            } else {
                true
            }
        }
    }

    // What the text input system tells the view about a key: see `keyDown:`.
    // The view draws its own text fields and shows no composition, so there
    // is no text here to ask about, only text to take.
    unsafe impl NSTextInputClient for ContentView {
        /// Typed text, composed if a dead key or an input method had a part
        /// in it. The emoji picker and dictation type through here too.
        #[unsafe(method(insertText:replacementRange:))]
        fn insert_text(&self, string: &AnyObject, _replacement: NSRange) {
            let said = self.ivars();
            said.text.set(true);
            said.composing.set(0);
            let text = printable(&plain(string));
            if !text.is_empty() && app::input_state().1 {
                app::input(|view| view.text_input(&text));
            }
        }

        /// Not text: Return, an arrow, Escape. `keyDown:` goes on with it.
        #[unsafe(method(doCommandBySelector:))]
        fn do_command_by_selector(&self, _selector: Sel) {
            self.ivars().command.set(true);
        }

        /// Text that is not final yet, such as a dead key.
        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        fn set_marked_text(&self, string: &AnyObject, _selected: NSRange, _replacement: NSRange) {
            let said = self.ivars();
            said.text.set(true);
            said.composing.set(plain(string).encode_utf16().count());
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            self.ivars().composing.set(0);
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            self.ivars().composing.get() > 0
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            match self.ivars().composing.get() {
                0 => no_range(),
                length => NSRange::new(0, length),
            }
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            no_range()
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        fn attributed_substring(&self, _range: NSRange, _actual: *mut NSRange) -> Option<Retained<NSAttributedString>> {
            None
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes_for_marked_text(&self) -> Retained<NSArray<NSString>> {
            NSArray::new()
        }

        /// Where the accent popup and an input method's candidates go, on
        /// the screen: at the caret, where it was last drawn. Before one
        /// has been drawn they get the bottom left corner of the window.
        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        fn first_rect_for_character_range(&self, _range: NSRange, _actual: *mut NSRange) -> NSRect {
            let rect = match app::caret() {
                Some(c) => NSRect::new(NSPoint::new(c.x as f64, c.y as f64), NSSize::new(c.w as f64, c.h as f64)),
                None => NSRect::new(NSPoint::new(0.0, self.bounds().size.height), NSSize::new(0.0, 0.0)),
            };
            let in_window = self.convertRect_toView(rect, None);
            self.window().map_or(in_window, |window| window.convertRectToScreen(in_window))
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index_for_point(&self, _point: NSPoint) -> usize {
            0
        }
    }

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
        let this = Self::alloc(mtm).set_ivars(TextInput::default());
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
        // A click ends a composition: the dead key is forgotten.
        if self.ivars().composing.replace(0) > 0 {
            if let Some(context) = self.inputContext() {
                context.discardMarkedText();
            }
        }
        let (x, y) = self.point(event);
        let mods = modifiers(event);
        let double = button == MouseButton::Left && event.clickCount() % 2 == 0;
        app::act(|view| view.mouse_down(x, y, button, mods, double));
        // In a text field the press is drawn at once: drawing is what finds
        // the character under the pointer, and a drag that follows before
        // the next frame would otherwise select from where the caret was.
        if app::input_state().1 {
            app::paint();
        }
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

        /// Ferrite > About Ferrite.
        #[unsafe(method(showAbout:))]
        fn show_about(&self, _sender: Option<&AnyObject>) {
            native::about();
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
