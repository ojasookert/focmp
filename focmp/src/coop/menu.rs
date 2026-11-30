//! In-game COOP menu: main menu → COOP → HOST / JOIN, with a live lobby page.
//!
//! Built inside the game's own menu system, so it looks native:
//!   - every page in `objMenu.pages` is a `Menu_class` instance; we clone
//!     `page_play_menu` with `variable_clone`, then rebind only the methods
//!     that were bound to the source page (method_get_self == source) to the
//!     clone with `method(clone, method_value)`
//!   - items are `{text, script_id: "open_page"|"go_back", script_var, x1..y2, ...}`
//!     structs cloned from existing items
//!   - actions are edge-triggered when `global.page.active` *changes* to one
//!     of our pages; leaving the lobby pages ends the session
//!
//! Pages:
//!   page_coop             HOST, JOIN, back
//!   page_coop_host        lobby (hosting): status, 3 player slots, back (= stop hosting)
//!   page_coop_join        join targets: localhost, clipboard address, back
//!   page_coop_lobby_local lobby (joined 127.0.0.1)
//!   page_coop_lobby_clip  lobby (joined the address on the clipboard)
//! Later: a Steam friends/lobbies list on the JOIN page.

use super::Coop;
use crate::engine::{G, V, is_struct, real, truthy};
use crate::gm::RValue;
use crate::hooks::{self, ScriptFn};
use crate::net::{DEFAULT_PORT, MAX_PLAYERS};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use crate::net::Role;

static ACTION: Mutex<Option<String>> = Mutex::new(None);

struct ColorLabel {
    x: f64,
    y: f64,
    text: String,
    color: f64,
    align: f64,
    font: V,
    chip: Option<(f64, f64)>,
    scale: f64,
}
static COLOR_LABELS: Mutex<Vec<ColorLabel>> = Mutex::new(Vec::new());
struct PlainRect { x1: f64, y1: f64, x2: f64, y2: f64, color: f64 }
static PING_RECTS: Mutex<Vec<PlainRect>> = Mutex::new(Vec::new());
static PING_CLOCK: LazyLock<Instant> = LazyLock::new(Instant::now);

// Palette previews must show the actual player color, not the menu LUT's
// replacement hue. Only these labels/swatches bypass the native UI effects.
pub fn draw_color_labels(g: G, caller: *mut c_void, other: *mut c_void) {
    let labels = std::mem::take(&mut *COLOR_LABELS.lock().unwrap());
    let rects = std::mem::take(&mut *PING_RECTS.lock().unwrap());
    if labels.is_empty() && rects.is_empty() { super::friend_lobbies::draw_avatars(g, caller, other); return; }
    let saved = ["draw_get_color", "draw_get_alpha", "draw_get_font", "draw_get_halign", "draw_get_valign"].map(|n| g.call(n, &[]));
    let shader = g.call("shader_current", &[]);
    g.call("shader_reset", &[]);
    g.call("draw_set_alpha", &[real(1.0)]);
    g.call("draw_set_valign", &[real(1.0)]);
    for rect in rects {
        g.call("draw_set_color", &[real(rect.color)]);
        g.call("draw_rectangle", &[real(rect.x1), real(rect.y1), real(rect.x2), real(rect.y2), crate::engine::boolean(false)]);
    }
    for label in labels {
        g.call("draw_set_font", &[label.font]);
        g.call("draw_set_halign", &[real(label.align)]);
        for (offset, color) in [(1.0, 0.0), (0.0, label.color)] {
            g.call("draw_set_color", &[real(color)]);
            g.call("draw_text_transformed", &[real(label.x + offset), real(label.y + offset), g.s(&label.text), real(label.scale), real(label.scale), real(0.0)]);
        }
        if let Some((x, y)) = label.chip {
            g.call("draw_set_color", &[real(label.color)]);
            g.call("draw_rectangle", &[real(x), real(y - 4.0), real(x + 8.0), real(y + 4.0), crate::engine::boolean(false)]);
        }
    }
    for (name, value) in ["draw_set_color", "draw_set_alpha", "draw_set_font", "draw_set_halign", "draw_set_valign"].into_iter().zip(saved) { g.call(name, &[value]); }
    if crate::engine::asset_id(shader) >= 0 { g.call("shader_set", &[shader]); }
    super::friend_lobbies::draw_avatars(g, caller, other);
}

const OPEN_PAGE: &str = "gml_Script_open_page@Menu_class@Menu_class";
static ORIG_OPEN_PAGE: AtomicUsize = AtomicUsize::new(0);
static ORIG_DRAW: AtomicUsize = AtomicUsize::new(0);
const DRAW_PAGE: &str = "gml_Script_anon@13890@Menu_class@Menu_class";
const CONFIRM_PAGE: &str = "page_coop_confirm_start";

// The Win32 message pump also runs inside native menu construction (and Steam
// overlay callbacks). Only mutate pages at the start of a completed Menu.Step.
static MENU_STEP: AtomicUsize = AtomicUsize::new(0);
pub fn install(g: G) {
    super::team_hud::install(g);
    super::friend_lobbies::install(g);
    if MENU_STEP.load(Ordering::Relaxed) == 0 {
        match hooks::install(g.rt, "gml_Object_objMenu_Step_0", menu_step as *const ()) {
            Ok(f) => MENU_STEP.store(f as usize, Ordering::SeqCst),
            Err(e) => crate::log(&format!("coop menu: {e}")),
        }
    }
}
unsafe extern "C-unwind" fn menu_step(s: *mut c_void, o: *mut c_void) {
    let _pump = crate::block_pump();
    if let Some(g) = G::new() {
        if let Ok(mut c) = super::COOP.try_lock() {
            let instance = unsafe { g.rt.builtin_var_of("id", s) }.map(|v| crate::engine::key(&v));
            if instance != c.menu.instance {
                super::enemies::PUPPET_MODE.store(false, Ordering::Relaxed);
                c.menu.instance = instance;
                c.menu.last_page.clear();
                *ACTION.lock().unwrap() = None;
            }
            tick(g, &mut c);
            invites(g, &mut c);
            reopen_lobby(g, &mut c);
        }
    }
    let f: unsafe extern "C-unwind" fn(*mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(MENU_STEP.load(Ordering::Relaxed)) };
    unsafe { f(s, o) };
}

/// `open_page(name)` ignores pages it didn't create, so our pages are opened
/// here: push the current page on `global.page.old` (what the game's back
/// button pops) and make ours active. Other pages go to the original.
unsafe extern "C-unwind" fn hk_open_page(
    self_: *mut c_void,
    other: *mut c_void,
    ret: *mut RValue,
    argc: i32,
    args: *mut *mut RValue,
) -> *mut RValue {
    let name = if argc > 0 && !args.is_null() { unsafe { (**args).as_str() } } else { None };
    if let (Some(name), Some(g)) = (name, G::new()) {
        // Native "previous_page" navigation also uses page.next, which our
        // inserted pages do not populate. Handle our history here for both
        // Escape/controller Back and button clicks.
        let current = g.str_of(&g.get(g.global("page"), "active"));
        if name == "previous_page" && current.starts_with("page_coop") {
            *ACTION.lock().unwrap() = Some("page_coop_act_back".into());
            if !ret.is_null() { unsafe { *ret = V::undefined() }; }
            return ret;
        }
        if name.starts_with("page_coop_act_") {
            *ACTION.lock().unwrap() = Some(name);
            if !ret.is_null() { unsafe { *ret = RValue::undefined() }; }
            return ret;
        }
        if name.starts_with("page_coop") {
            let gp = g.global("page");
            let old = g.get(gp, "old");
            let cur = g.get(gp, "active");
            g.call("array_push", &[old, cur]);
            activate(g, &name);
            if !ret.is_null() {
                unsafe { *ret = RValue::undefined() };
            }
            return ret;
        }
    }
    let orig: ScriptFn = unsafe { std::mem::transmute(ORIG_OPEN_PAGE.load(Ordering::Relaxed)) };
    unsafe { orig(self_, other, ret, argc, args) }
}

#[derive(Default)]
pub struct MenuState {
    pub start_error: Option<String>,
    /// The lobby page this session was entered through, and a request to
    /// reopen it once the main menu exists again (after a team wipe).
    lobby_page: String,
    pending_lobby: Option<String>,
    lobby_steps: u8,
    last_page: String,
    instance: Option<u64>,
    escape_down: bool,
    pending_invite: Option<u64>,
    invite_error: Option<String>,
    friends: super::friend_lobbies::Panel,
}

pub(super) fn preview_friends(c: &mut Coop, ids: &[&str]) -> String { c.menu.friends.preview(ids) }

impl MenuState {
    /// Ask for the session's lobby page to be shown again. Sessions started
    /// from the console never opened one; any lobby page draws the same panel.
    pub(super) fn resume_lobby(&mut self, host: bool) {
        let page = if host { "page_coop_host" } else if self.lobby_page.is_empty() || self.lobby_page == "page_coop_host" { "page_coop_lobby_invite" } else { &self.lobby_page };
        self.pending_lobby = Some(page.to_owned());
        self.lobby_steps = 0;
    }
}

#[derive(Clone, Copy)]
enum Act {
    Open(&'static str),
    Back,
}

const LOBBY_PAGES: [&str; 4] = ["page_coop_host", "page_coop_lobby_local", "page_coop_lobby_clip", "page_coop_lobby_invite"];

// Lobby layout (640x360 GUI). The subtitle row holds only short text, so
// nothing can run under the Start from save checkbox; the Steam lobby code
// sits in gray beside the title instead.
const MARGIN_X: f64 = 52.0;
const RIGHT_X: f64 = 588.0;
// "Start from save [x]": the box sits on the right margin, label to its left.
const SAVE_BOX_X: f64 = RIGHT_X - 136.0;
// Colour picker: the left arrow's tip sits on the margin; its click box
// reaches a little past it. The right arrow clears the widest palette name.
const COLOR_ARROW_W: f64 = 18.0;
const COLOR_PREV_X: f64 = MARGIN_X - 6.0;
const COLOR_NAME_X: f64 = MARGIN_X + 26.0;
const COLOR_NEXT_X: f64 = COLOR_NAME_X + 46.0;

/// Layout QA only: the local TCP rig cannot create a Steam lobby, so
/// FOCMP_PREVIEW_LOBBY_CODE shows the Steam-only lobby controls with this
/// code. It never reaches the network.
fn preview_code() -> Option<&'static str> {
    static CODE: LazyLock<Option<String>> = LazyLock::new(|| {
        std::env::var("FOCMP_PREVIEW_LOBBY_CODE").ok().filter(|code| !code.is_empty() && code.len() <= 20 && code.bytes().all(|b| b.is_ascii_digit()))
    });
    CODE.as_deref()
}
fn steam_controls() -> bool {
    crate::config::get().transport == crate::config::Transport::Steam || preview_code().is_some()
}
fn lobby_code(c: &Coop) -> Option<String> {
    let net = c.net.as_ref()?;
    net.lobby_code().or_else(|| preview_code().filter(|_| net.connected()).map(str::to_owned))
}
/// The lobby item tagged with `role` in build(); positions are not indices.
fn lobby_item(g: G, items: V, role: &str) -> Option<V> {
    (0..g.arr_len(items)).map(|i| g.arr_get(items, i)).find(|item| g.get(*item, "focmp_role").as_str().as_deref() == Some(role))
}
/// Shorten `text` until it fits `width` in the current font.
fn fit(g: G, text: &str, width: f64) -> String {
    let wide = |s: &str| g.call("string_width", &[g.s(s)]).as_f64().unwrap_or(0.0) > width;
    if !wide(text) { return text.to_owned(); }
    let mut cut: String = text.chars().collect();
    while cut.pop().is_some() {
        let candidate = format!("{}...", cut.trim_end());
        if !wide(&candidate) { return candidate; }
    }
    String::new()
}


pub fn tick(g: G, c: &mut Coop) {
    // Native main-menu cancellation handles only its built-in destinations.
    // Use an edge on Escape for inserted pages; held keys must not pop twice.
    let escape = truthy(&g.call("keyboard_check", &[real(27.0)]));
    if escape && !c.menu.escape_down && g.first("objMenu").is_some() {
        let page = g.str_of(&g.get(g.global("page"), "active"));
        if page.starts_with("page_coop") { *ACTION.lock().unwrap() = Some("page_coop_act_back".into()); }
    }
    c.menu.escape_down = escape;
    let action = ACTION.lock().unwrap().take();
    if let Some(action) = action {
        match action.as_str() {
            "page_coop_act_saved" => c.toggle_saved(g),
            "page_coop_act_ready" => c.toggle_ready(),
            "page_coop_act_color_prev" => c.cycle_color(false),
            "page_coop_act_color_next" => c.cycle_color(true),
            "page_coop_act_copy" => {if let Some(code)=lobby_code(c){g.call("clipboard_set_text",&[g.s(&code)]);}},
            "page_coop_act_invite" => {
                let result = c.net.as_ref().and_then(|n| n.lobby_code()).and_then(|s| s.parse().ok())
                    .ok_or_else(|| "The Steam lobby is not ready yet".to_string())
                    .and_then(crate::steam::invite_friends);
                c.menu.invite_error = result.err();
            }
            "page_coop_act_back" => {
                let page = g.global("page");
                let old = g.get(page, "old");
                let previous = if g.arr_len(old) > 0 { g.call("array_pop", &[old]) } else { g.s("page_top_menu") };
                activate(g, &g.str_of(&previous));
            }
            "page_coop_act_start" | "page_coop_act_force_start" => {
                let force = action == "page_coop_act_force_start";
                let result = super::host_start_run(c, force);
                c.menu.start_error = (super::rooms::RUN_SEED.load(Ordering::Relaxed) == 0).then_some(result.clone());
                crate::log(&format!("coop lobby: {result}"));
            }
            _ => {
                if let Some(index) = action.strip_prefix("page_coop_act_friend_").and_then(|s| s.parse::<usize>().ok()) {
                    if let Some(id) = c.menu.friends.lobby(index) { c.menu.pending_invite = Some(id); }
                }
            }
        }
    }
    // FOCMP_NO_MENU=1: leave the game's menu untouched (A/B testing).
    static DISABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("FOCMP_NO_MENU").is_ok_and(|v| v == "1"));
    if *DISABLED {
        return;
    }
    let Some(menu) = g.first("objMenu") else {
        c.menu.last_page.clear();
        return;
    };
    let pages = g.get(menu, "pages");
    if !is_struct(&pages) {
        return;
    }
    if ORIG_OPEN_PAGE.load(Ordering::Relaxed) == 0 {
        match hooks::install(g.rt, OPEN_PAGE, hk_open_page as *const ()) {
            Ok(t) => ORIG_OPEN_PAGE.store(t as usize, Ordering::SeqCst),
            Err(e) => {
                crate::log(&format!("coop menu: {e}"));
                return;
            }
        }
    }
    if ORIG_DRAW.load(Ordering::Relaxed) == 0 {
        match hooks::install(g.rt, DRAW_PAGE, hk_draw_page as *const ()) {
            Ok(t) => ORIG_DRAW.store(t as usize, Ordering::SeqCst),
            Err(e) => { crate::log(&format!("coop panel: {e}")); return; }
        }
    }
    if !struct_has(g, pages, "page_coop") {
        if let Err(e) = build(g, pages) {
            crate::log(&format!("coop menu: build failed: {e}"));
            return;
        }
        crate::log("coop menu: COOP pages added to the main menu");
    }
    super::controls::extend_menu(g, pages);
    let active = g.str_of(&g.get(g.global("page"), "active"));
    if active != c.menu.last_page {
        on_enter(g, c, &active);
        c.menu.last_page = active.clone();
    }
    if LOBBY_PAGES.contains(&active.as_str()) || active == CONFIRM_PAGE {
        refresh_lobby(g, c, pages, &active);
    }
    c.menu.friends.update(g, g.get(pages, "page_coop"), active == "page_coop");
}

/// Handle both overlay accepts and Steam's launch-time +connect_lobby argument.
/// Wait for native pages to exist; do not read or overwrite the clipboard.
pub fn poll_invites(g: G, c: &mut Coop) {
    if let Some(id) = crate::steam::poll_invite() {
        let same = c.net.as_ref().and_then(|n|n.lobby_code()).is_some_and(|code|code == id.to_string());
        if same { c.menu.pending_invite = None; return; }
        c.menu.pending_invite = Some(id);
        crate::log(&format!("Steam invites: accepted lobby {id}"));
        if g.room_name() != "Room_main_menu" {
            g.call("show_message_async", &[g.s("Steam invite accepted. Return to the main menu to join.")]);
        }
    }
}

// Navigation is applied only by menu_step after native page construction.
fn invites(g: G, c: &mut Coop) {
    let Some(id) = c.menu.pending_invite else { return };
    if g.room_name() != "Room_main_menu" { return; }
    let Some(menu) = g.first("objMenu") else { return };
    if !struct_has(g,g.get(menu,"pages"),"page_coop_lobby_invite") { return; }
    c.menu.pending_invite = None;
    c.menu.invite_error = None;
    c.join(g,&id.to_string());
    let page = g.global("page");
    let old = g.call("array_create", &[real(1.0),g.s("page_coop")]);
    g.set(page,"old",old);
    activate(g, "page_coop_lobby_invite");
    c.menu.lobby_page = "page_coop_lobby_invite".into();
    c.menu.last_page = "page_coop_lobby_invite".into();
}

/// Back from a run with the session intact: show its lobby again. Entering
/// the page the ordinary way would host or join a second time, so mark it as
/// already entered, exactly as an accepted invite does.
///
/// A freshly created main menu puts its own top page back during its first
/// steps, so keep asking until the lobby page has stayed up for a few of them.
fn reopen_lobby(g: G, c: &mut Coop) {
    let Some(name) = c.menu.pending_lobby.clone() else { return };
    if c.net.is_none() { c.menu.pending_lobby = None; return; }
    if g.room_name() != "Room_main_menu" { return; }
    let Some(menu) = g.first("objMenu") else { return };
    if !struct_has(g, g.get(menu, "pages"), &name) { return; }
    let page = g.global("page");
    if g.str_of(&g.get(page, "active")) == name {
        c.menu.lobby_steps += 1;
        if c.menu.lobby_steps >= 10 { c.menu.pending_lobby = None; }
    } else {
        c.menu.lobby_steps = 0;
        g.set(page, "old", g.call("array_create", &[real(1.0), g.s("page_coop")]));
        activate(g, &name);
    }
    c.menu.lobby_page = name.clone();
    c.menu.last_page = name;
}

fn activate(g: G, name: &str) {
    let Some(menu) = g.first("objMenu") else { return };
    let pages = g.get(menu, "pages");
    if !struct_has(g, pages, name) { return; }
    let gp = g.global("page");
    let current = g.get(pages, &g.str_of(&g.get(gp, "active")));
    if is_struct(&current) {
        let cleanup = g.get(current, "destroy_objects");
        if truthy(&g.call("is_method", &[cleanup])) {
            g.call("method_call", &[cleanup, g.call("array_create", &[real(0.0)])]);
        }
    }
    // Match native open_page's transition bookkeeping, including its paired
    // forward/back stacks and the controller's one-frame input reset.
    g.set(gp, "next", g.call("array_create", &[real(0.0)]));
    g.set(gp, "active", g.s(name));
    let page = g.get(pages, name);
    g.set(g.get(page, "controller"), "opened_new_page", crate::engine::boolean(true));
}

fn on_enter(g: G, c: &mut Coop, page: &str) {
    let was_lobby = LOBBY_PAGES.contains(&c.menu.last_page.as_str()) || c.menu.last_page == CONFIRM_PAGE;
    if LOBBY_PAGES.contains(&page) { c.menu.lobby_page = page.to_owned(); }
    match page {
        "page_coop_host" => {
            // Returning from confirmation must preserve the current session.
            if c.menu.last_page != CONFIRM_PAGE { c.host(g, DEFAULT_PORT); }
        },
        "page_coop_lobby_local" => c.join(g, &format!("127.0.0.1:{DEFAULT_PORT}")),
        "page_coop_lobby_clip" => {
            let clip = g.str_of(&g.call("clipboard_get_text", &[])).trim().to_string();
            if clip.is_empty() || clip.len() > 64 || clip.contains(char::is_whitespace) {
                c.status = if crate::config::get().transport==crate::config::Transport::Steam {"Copy the host’s Steam lobby code first"}else{"Copy the host address first (IP or host:port)"}.into();
            } else {
                let addr = if crate::config::get().transport==crate::config::Transport::Steam || clip.contains(':') { clip } else { format!("{clip}:{DEFAULT_PORT}") };
                c.join(g, &addr);
            }
        }
        // Back out of a lobby to the COOP/JOIN pages ends the session.
        // Leaving the menu entirely (starting a run) keeps it.
        // (Not while a lobby is being reopened after a run: the new menu's own
        // top page showing up for a step is not the player backing out.)
        "page_coop" | "page_coop_join" | "page_top_menu" if was_lobby && c.menu.pending_lobby.is_none() && super::rooms::RUN_SEED.load(Ordering::Relaxed) == 0 => c.leave(g),
        _ => {}
    }
}

fn struct_has(g: G, st: V, name: &str) -> bool {
    crate::engine::truthy(&g.call("struct_exists", &[st, g.s(name)]))
}

fn build(g: G, pages: V) -> Result<(), String> {
    let top = g.get(pages, "page_top_menu");
    let play = g.get(pages, "page_play_menu");
    if !is_struct(&top) || !is_struct(&play) {
        return Err("page_top_menu/page_play_menu missing".into());
    }
    let top_items = g.get(top, "items");
    let n = g.arr_len(top_items);
    // Templates: an open_page item and a go_back item.
    let mut open_tmpl = None;
    let mut back_tmpl = None;
    for p in ["page_top_menu", "page_play_menu", "page_options"] {
        let items = g.get(g.get(pages, p), "items");
        for i in 0..g.arr_len(items) {
            let it = g.arr_get(items, i);
            match g.str_of(&g.get(it, "script_id")).as_str() {
                "open_page" if open_tmpl.is_none() => open_tmpl = Some(it),
                "go_back" if back_tmpl.is_none() => back_tmpl = Some(it),
                _ => {}
            }
        }
    }
    let (open_tmpl, back_tmpl) = (open_tmpl.ok_or("no open_page item")?, back_tmpl.ok_or("no go_back item")?);

    let item = |text: &str, act: &Act| -> V {
        let src = if matches!(act, Act::Back) { back_tmpl } else { open_tmpl };
        let root=g.s("focmp_ui_item");
        let it = g.call("variable_clone", &[src]);
        g.call("variable_global_set", &[root,it]);
        g.set(it, "text", g.s(text));
        match act {
            Act::Open(page) => {
                g.set(it, "script_id", g.s("open_page"));
                g.set(it, "script_var", g.s(page));
            }
            Act::Back => {
                g.set(it, "script_id", g.s("open_page"));
                g.set(it, "script_var", g.s("page_coop_act_back"));
            }

        }
        it
    };

    let mk_page = |name: &str, title: &str, items: &[(&str, Act)]| -> Result<(), String> {
        let page = clone_page(g, play)?;
        g.set(pages, name, page);
        g.set(page, "page_name", g.s(name));
        g.set(page, "page_title", g.s(title));
        let arr = g.call("array_create", &[real(0.0)]);
        g.set(page, "items", arr);
        for (text, act) in items {
            g.call("array_push", &[arr, item(text, act)]);
        }
        layout(g, arr);
        for i in 0..g.arr_len(arr) {
            let it = g.arr_get(arr, i);
            if name != "page_coop" { g.set(it, "x2", real(g.num(it, "x1") + 240.0)); }
        }
        g.set(page, "items", arr);
        // len_items is a native method, rebound by clone_page. It reads the
        // current items array; replacing it with a count corrupts later calls
        // from objMenuText.Create (numeric values dispatch as function IDs).
        g.call("struct_set", &[pages, g.s(name), page]);
        Ok(())
    };

    mk_page("page_coop", "COOP", &[("host", Act::Open("page_coop_host")), ("join", Act::Open("page_coop_join")), ("back", Act::Back)])?;
    if crate::config::get().transport == crate::config::Transport::Steam {
        mk_page("page_coop_join", "JOIN", &[
            ("paste lobby code", Act::Open("page_coop_lobby_clip")),
            ("back", Act::Back),
        ])?;
    } else {
        mk_page("page_coop_join", "JOIN", &[
            ("join on this computer", Act::Open("page_coop_lobby_local")),
            ("paste address", Act::Open("page_coop_lobby_clip")),
            ("back", Act::Back),
        ])?;
    }

    for name in LOBBY_PAGES {
        let hosting = name == "page_coop_host";
        // (role, label, action, x, y, width, height, secondary)
        let mut controls: Vec<(&str, &str, Act, f64, f64, f64, f64, bool)> = vec![
            ("ready", "Ready", Act::Open("page_coop_act_ready"), if hosting { 310.0 } else { 454.0 }, 286.0, if hosting { 128.0 } else { 134.0 }, 28.0, false),
        ];
        if hosting {
            controls.push(("start", "Start run", Act::Open("page_coop_act_start"), 454.0, 286.0, 134.0, 28.0, false));
            controls.push(("force", "Start anyway...", Act::Open(CONFIRM_PAGE), 446.0, 265.0, 142.0, 16.0, true));
        }
        controls.push(("leave", "Leave lobby", Act::Back, 52.0, 286.0, 124.0, 28.0, false));
        controls.push(("color_prev", "<", Act::Open("page_coop_act_color_prev"), COLOR_PREV_X, 265.0, COLOR_ARROW_W, 16.0, true));
        controls.push(("color_next", ">", Act::Open("page_coop_act_color_next"), COLOR_NEXT_X, 265.0, COLOR_ARROW_W, 16.0, true));
        controls.push(("saved", "Start from save", Act::Open("page_coop_act_saved"), SAVE_BOX_X, 70.0, RIGHT_X - SAVE_BOX_X, 20.0, true));
        if steam_controls() {
            controls.push(("copy", "Copy lobby code", Act::Open("page_coop_act_copy"), 266.0, 265.0, 168.0, 16.0, true));
            controls.push(("invite", "Invite friends", Act::Open("page_coop_act_invite"), 184.0, 286.0, 118.0, 28.0, false));
        }
        let actions: Vec<(&str, Act)> = controls.iter().map(|c| (c.1, c.2)).collect();
        mk_page(name, "CO-OP LOBBY", &actions)?;
        let arr = g.get(g.get(pages, name), "items");
        for (i, (role, _, _, x, y, w, h, secondary)) in controls.iter().enumerate() {
            let item = g.arr_get(arr, i);
            position_button(g, item, *x, *y, *w, *h);
            g.set(item, "focmp_role", g.s(role));
            if *secondary { g.set(item, "focmp_secondary", real(1.0)); }
        }
    }
    mk_page(CONFIRM_PAGE, "START RUN?", &[
        ("Cancel", Act::Back), ("Start anyway", Act::Open("page_coop_act_force_start")),
    ])?;
    let arr = g.get(g.get(pages, CONFIRM_PAGE), "items");
    position_button(g, g.arr_get(arr, 0), 178.0, 246.0, 130.0, 28.0);
    position_button(g, g.arr_get(arr, 1), 326.0, 246.0, 136.0, 28.0);

    // Insert COOP directly under PLAY, wherever PLAY is (e.g. below a
    // CONTINUE item when a run is in progress). Fallback: second slot.
    let play_i = (0..n).find(|&i| g.str_of(&g.get(g.arr_get(top_items, i), "text")).eq_ignore_ascii_case("play"));
    let at = play_i.map_or(1.min(n), |i| i + 1);
    let coop = item("coop", &Act::Open("page_coop"));
    g.call("array_insert", &[top_items, real(at as f64), coop]);
    layout(g, top_items);
    Ok(())
}

/// Deep-clone a Menu_class page and make the copy self-contained.
///
/// `variable_clone` copies nested structs (e.g. the page's `controller`,
/// which tracks mouse focus), but every method value still points at the
/// *original* struct it was bound to. So walk original and clone side by side,
/// record original→clone for every struct, then rebind each method whose
/// owner was cloned to that owner's copy with `method(copy, method_value)`.
/// (`method_get_index` + `method()` is wrong in this YYC build: the index is
/// read as a built-in, e.g. camera_apply.)
fn clone_page(g: G, src: V) -> Result<V, String> {
    let root=clone_roots(g);
    let page = g.call("variable_clone", &[src]);
    g.call("variable_global_set", &[root, page]);
    if !is_struct(&page) || !truthy(&g.call("is_struct", &[page])) {
        return Err("variable_clone failed".into());
    }
    let mut map: Vec<(u64, V)> = Vec::new();
    pair_structs(g, src, page, 0, &mut map);
    rebind(g, page, &map, 0);
    Ok(page)
}

/// Clone UI data, rooting the returned value is the caller's responsibility.
/// Rebind methods whose owners were cloned, preserving external bindings.
pub fn clone_ui_value(g: G, src: V) -> V {
    let root=clone_roots(g);
    let copy = g.call("variable_clone", &[src]);
    g.call("variable_global_set", &[root, copy]);
    let mut map = Vec::new();
    pair_values(g, src, copy, 0, &mut map);
    for (_, st) in &map { rebind(g, *st, &map, 0); }
    copy
}

fn clone_roots(g:G)->V {
    let root=g.s("focmp_ui_clone");
    let work=g.s("focmp_ui_work");
    g.call("variable_global_set", &[work,g.call("array_create",&[real(0.0)])]);
    root
}
fn clone_names(g:G,st:V)->V {
    let names=g.call("struct_get_names",&[st]);
    g.call("array_push",&[g.global("focmp_ui_work"),names]);
    names
}

fn is_plain_struct(g: G, v: V) -> bool {
    is_struct(&v) && truthy(&g.call("is_struct", &[v])) && !truthy(&g.call("is_method", &[v]))
}

/// Record original→clone for `orig`/`copy` and every nested struct (through arrays too).
fn pair_structs(g: G, orig: V, copy: V, depth: u32, map: &mut Vec<(u64, V)>) {
    if depth > 6 || map.iter().any(|(k, _)| *k == crate::engine::key(&orig)) {
        return;
    }
    map.push((crate::engine::key(&orig), copy));
    let names = clone_names(g, orig);
    for i in 0..g.arr_len(names) {
        let name = g.arr_get(names, i);
        let (ov, cv) = (g.call("struct_get", &[orig, name]), g.call("struct_get", &[copy, name]));
        pair_values(g, ov, cv, depth + 1, map);
    }
}

fn pair_values(g: G, ov: V, cv: V, depth: u32, map: &mut Vec<(u64, V)>) {
    if is_plain_struct(g, ov) && is_plain_struct(g, cv) && crate::engine::key(&ov) != crate::engine::key(&cv) {
        pair_structs(g, ov, cv, depth, map);
    } else if truthy(&g.call("is_array", &[ov])) && truthy(&g.call("is_array", &[cv])) && depth <= 6 {
        let n = g.arr_len(ov).min(g.arr_len(cv)).min(64);
        for i in 0..n {
            pair_values(g, g.arr_get(ov, i), g.arr_get(cv, i), depth + 1, map);
        }
    }
}

/// Rebind methods inside `st` (and nested structs/arrays) to the cloned owners.
fn rebind(g: G, st: V, map: &[(u64, V)], depth: u32) {
    if depth > 6 {
        return;
    }
    let names = clone_names(g, st);
    for i in 0..g.arr_len(names) {
        let name = g.arr_get(names, i);
        let v = g.call("struct_get", &[st, name]);
        if truthy(&g.call("is_method", &[v])) {
            let owner = g.call("method_get_self", &[v]);
            if let Some((_, copy)) = map.iter().find(|(k, _)| *k == crate::engine::key(&owner)) {
                let m = g.call("method", &[*copy, v]);
                g.call("struct_set", &[st, name, m]);
            }
        } else if is_plain_struct(g, v) && map.iter().any(|(_, c)| crate::engine::key(c) == crate::engine::key(&v)) {
            rebind(g, v, map, depth + 1);
        } else if truthy(&g.call("is_array", &[v])) {
            for j in 0..g.arr_len(v).min(64) {
                let e = g.arr_get(v, j);
                if is_plain_struct(g, e) && map.iter().any(|(_, c)| crate::engine::key(c) == crate::engine::key(&e)) {
                    rebind(g, e, map, depth + 1);
                }
            }
        }
    }
}

/// Bottom-aligned column layout used by the game's menus (29 px rows, last row at y 295).
pub(super) fn layout(g: G, items: V) {
    let n = g.arr_len(items);
    for i in 0..n {
        let it = g.arr_get(items, i);
        let y1 = 295.0 - 29.0 * (n - 1 - i) as f64;
        g.set(it, "i", real(i as f64));
        g.set(it, "y1", real(y1));
        g.set(it, "y_sel", real(y1));
        g.set(it, "y2", real(y1 + 23.0));
        g.set(it, "y_text", real(y1 + 12.5));
    }
}

fn position_button(g: G, item: V, x: f64, y: f64, w: f64, h: f64) {
    for (name, value) in [("x1", x), ("x2", x + w), ("x_text", x + 12.0), ("y1", y), ("y2", y + h), ("y_sel", y), ("y_text", y + h / 2.0)] {
        g.set(item, name, real(value));
    }
    g.set(item, "focmp_enabled", real(1.0));
}

fn action(g: G, item: V, enabled: bool, target: &str) {
    let script = if enabled { "open_page" } else { "" };
    if g.str_of(&g.get(item, "script_id")) != script {
        g.set(item, "script_id", g.s(script));
    }
    g.set(item, "script_var", g.s(target));
    g.set(item, "focmp_enabled", real(enabled as u8 as f64));
}

fn refresh_lobby(g: G, c: &mut Coop, pages: V, active: &str) {
    let items = g.get(g.get(pages, active), "items");
    let connected = c.net.as_ref().is_some_and(|n| n.connected() && n.my_id < MAX_PLAYERS as u8);
    let host = c.net.as_ref().is_some_and(|n| n.role == Role::Host);
    if active == CONFIRM_PAGE {
        action(g, g.arr_get(items, 1), connected && host && c.start_blocker(true).is_none(), "page_coop_act_force_start");
        return;
    }
    let item = |role: &str| lobby_item(g, items, role);
    let label = |item: V, text: &str| if g.str_of(&g.get(item, "text")) != text { g.set(item, "text", g.s(text)); };
    if let (Some(copy), Some(invite)) = (item("copy"), item("invite")) {
        let steam = connected && c.net.as_ref().is_some_and(|n| n.is_steam());
        action(g, copy, lobby_code(c).is_some(), "page_coop_act_copy");
        action(g, invite, steam, "page_coop_act_invite");
    }
    let ready = c.net.as_ref().is_some_and(|n| c.ready.get(n.my_id as usize).copied().unwrap_or(false));
    if let Some(ready_item) = item("ready") {
        label(ready_item, if ready { "Cancel ready" } else { "Ready" });
        // The host owns the ready votes; it cannot take one while it is away.
        action(g, ready_item, connected && !c.away(0), "page_coop_act_ready");
    }
    if let Some(saved) = item("saved") { action(g, saved, connected && host, "page_coop_act_saved"); }
    for (role, target) in [("color_prev", "page_coop_act_color_prev"), ("color_next", "page_coop_act_color_next")] {
        if let Some(arrow) = item(role) { action(g, arrow, connected, target); }
    }
    let startable = connected && host && c.start_blocker(false).is_none();
    if let Some(start) = item("start") { action(g, start, startable && c.everyone_ready(), "page_coop_act_start"); }
    if let Some(force) = item("force") { action(g, force, connected && host && c.start_blocker(true).is_none() && (!startable || !c.everyone_ready()), CONFIRM_PAGE); }
}

/// Replace only the lobby page's drawing. The native menu still owns mouse,
/// keyboard and controller input, selection, navigation and button actions.
unsafe extern "C-unwind" fn hk_draw_page(s: *mut c_void, o: *mut c_void, ret: *mut V, argc: i32, args: *mut *mut V) -> *mut V {
    if let Some(g) = G::new() {
        let page = V { v: s as u64, flags: 0, kind: crate::gm::KIND_OBJECT };
        let name = g.str_of(&g.get(page, "page_name"));
        if LOBBY_PAGES.contains(&name.as_str()) || name == CONFIRM_PAGE {
            if let Ok(c) = super::COOP.try_lock() {
                draw_panel(g, page, &c, name == CONFIRM_PAGE);
                if !ret.is_null() { unsafe { *ret = V::undefined() }; }
                return ret;
            }
        }
    }
    let f: ScriptFn = unsafe { std::mem::transmute(ORIG_DRAW.load(Ordering::Relaxed)) };
    let result=unsafe { f(s, o, ret, argc, args) };
    if let Some(g)=G::new(){if let Ok(c)=super::COOP.try_lock(){
        let page=V{v:s as u64,flags:0,kind:crate::gm::KIND_OBJECT};
        super::ending::draw(g,page,&c);
        c.menu.friends.draw(g,page);
    }}
    result
}

fn rgb(r: u32, g: u32, b: u32) -> f64 { (r | g << 8 | b << 16) as f64 }

fn draw_panel(g: G, page: V, c: &Coop, confirm: bool) {
    let mut color_labels = COLOR_LABELS.lock().unwrap();
    color_labels.clear();
    let mut ping_rects = PING_RECTS.lock().unwrap();
    ping_rects.clear();
    let saved = [g.call("draw_get_color", &[]), g.call("draw_get_alpha", &[]), g.call("draw_get_font", &[]), g.call("draw_get_halign", &[]), g.call("draw_get_valign", &[])];
    g.call("draw_set_alpha", &[real(1.0)]);
    g.call("draw_set_font", &[g.get(page, "font_menu")]);
    g.call("draw_set_halign", &[real(0.0)]);
    g.call("draw_set_valign", &[real(1.0)]);
    let accent = g.num(page, "main_color");
    let white = rgb(239, 246, 241);
    let muted = rgb(146, 163, 163);
    let green = rgb(102, 224, 162);
    let rect = |x1: f64, y1: f64, x2: f64, y2: f64, color: f64, outline: bool| {
        g.call("draw_set_color", &[real(color)]);
        g.call("draw_rectangle", &[real(x1), real(y1), real(x2), real(y2), crate::engine::boolean(outline)]);
    };
    let text = |x: f64, y: f64, label: &str, color: f64| {
        g.call("draw_set_color", &[real(color)]);
        g.call("draw_text", &[real(x), real(y), g.s(label)]);
    };
    rect(32.0, 28.0, 608.0, 330.0, rgb(8, 14, 17), false);
    rect(32.0, 28.0, 608.0, 330.0, accent, true);
    rect(32.0, 28.0, 608.0, 31.0, accent, false);

    let host = c.net.as_ref().is_some_and(|n| n.role == Role::Host);
    let connected = c.net.as_ref().is_some_and(|n| n.connected());
    let roster = c.roster();
    let waiting = roster.iter().filter(|(id, _, _)| !c.ready[*id as usize]).count();
    if confirm {
        text(52.0, 54.0, if waiting == 0 { "START RUN?" } else { "START WITHOUT EVERYONE READY?" }, accent);
        let readiness = if waiting == 0 { "Everyone is ready.".into() } else { format!("{waiting} player{} not ready.", if waiting == 1 { " is" } else { "s are" }) };
        text(72.0, 113.0, &readiness, white);
        text(72.0, 150.0, if c.saved_run { "Everyone loads their own saved loadout." } else { "Everyone will move to difficulty selection." }, white);
        if let Some(stage) = c.save_checkpoints[0].filter(|_| c.saved_run) {
            let mut y = 178.0;
            for (id, name, _) in &roster {
                if let Some(old) = c.save_checkpoints[*id as usize].filter(|old| *old != stage) {
                    let name = fit(g, name, 180.0);
                    text(72.0, y, &format!("{name}   {}.{} → {}.{}", old.level, old.sub, stage.level, stage.sub), accent);
                    y += 20.0;
                }
            }
        } else {
            text(72.0, 178.0, "Players cannot join once the run starts.", muted);
        }
        if !connected { text(72.0, 210.0, "The lobby is no longer connected.", accent); }
    } else {
        text(MARGIN_X, 54.0, "CO-OP LOBBY", accent);
        let code = lobby_code(c);
        if let Some(code) = &code {
            // Drawn after the menu effects, like the ping column: the menu LUT
            // turns this gray into plain white.
            let title = g.call("string_width", &[g.s("CO-OP LOBBY")]).as_f64().unwrap_or(80.0);
            color_labels.push(ColorLabel { x: MARGIN_X + title + 12.0, y: 54.0, text: code.clone(), color: muted, align: 0.0, font: g.get(page, "font_menu"), chip: None, scale: 1.0 });
        }
        let badge = if !connected { "NOT CONNECTED" } else if host { "YOU ARE HOSTING" } else { "JOINED" };
        g.call("draw_set_halign", &[real(2.0)]);
        text(RIGHT_X, 54.0, badge, muted);
        g.call("draw_set_halign", &[real(0.0)]);
        // A Steam lobby's 18-digit code is shown beside the title, not here:
        // with "Connected to" in front it ran under the Start from save box.
        let players = format!("{} of 3 players", roster.len());
        let subtitle = match &c.net {
            Some(_) if connected && code.is_some() => players,
            Some(n) if connected && host => format!("{}  /  {players}", n.addr),
            Some(n) if connected => format!("Connected to {}  /  {players}", n.addr),
            _ => c.status.chars().take(66).collect(),
        };
        text(MARGIN_X, 80.0, &fit(g, &subtitle, SAVE_BOX_X - 10.0 - MARGIN_X), muted);
        text(68.0, 113.0, "PLAYER", muted);
        text(375.0, 113.0, "PING", muted);
        color_labels.push(ColorLabel { x: 407.0, y: 113.0, text: "ms".into(), color: muted, align: 0.0, font: g.get(page, "font_menu"), chip: None, scale: 0.75 });
        text(470.0, 113.0, "STATUS", muted);
        for slot in 0..MAX_PLAYERS {
            let y = 142.0 + slot as f64 * 35.0;
            rect(52.0, y - 14.0, 588.0, y + 14.0, rgb(17, 26, 29), false);
            match roster.get(slot) {
                Some((id, name, me)) => {
                    let name: String = name.chars().filter(|ch| !ch.is_control() && *ch != '#').take(20).collect();
                    color_labels.push(ColorLabel { x: 68.0, y, text: format!("{}  {}", id + 1, name), color: super::colors::value(c.colors[*id as usize]), align: 0.0, font: g.get(page, "font_menu"), chip: None, scale: 1.0 });
                    let tag = match (*id == 0, me) { (true, true) => "YOU / HOST", (true, false) => "HOST", (false, true) => "YOU", _ => "" };
                    text(270.0, y, tag, muted);
                    if *id != 0 {
                        let ping = c.latency.ms[*id as usize];
                        let lit = match ping { Some(0..=49) => 4, Some(50..=99) => 3, Some(100..=149) => 2, Some(_) => 1, None => 0 };
                        let phase = PING_CLOCK.elapsed().as_millis() / 300;
                        let bad = lit == 1;
                        let blink = phase % 2 == 0;
                        let dim = rgb(40, 60, 60);
                        let pink = rgb(255, 60, 150);
                        for bar in 0..4 {
                            let color = if ping.is_none() && bar == (phase % 4) as usize { muted }
                                else if bar < lit { if bad { if blink { pink } else { dim } } else { white } }
                                else { dim };
                            let x = 375.0 + bar as f64 * 5.0;
                            // GameMaker includes the right/bottom pixel: 3px bars,
                            // 2px gaps, and heights 3/6/9/12 require inclusive bounds.
                            ping_rects.push(PlainRect { x1: x, y1: y + 7.0 - (bar + 1) as f64 * 3.0, x2: x + 2.0, y2: y + 6.0, color });
                        }
                        color_labels.push(ColorLabel { x: 401.0, y, text: super::latency::text(ping), color: if bad && blink { pink } else { muted }, align: 0.0, font: g.get(page, "font_menu"), chip: None, scale: 1.0 });
                    }
                    if c.saved_run {
                        let label = c.save_checkpoints[*id as usize].map_or_else(|| "Save unavailable".into(), |p| p.label());
                        color_labels.push(ColorLabel { x: 68.0, y: y + 13.0, text: label, color: muted, align: 0.0, font: g.get(page, "font_menu"), chip: None, scale: 0.75 });
                    }
                    if c.away(*id) { text(470.0, y, "In last run", muted); }
                    else { text(470.0, y, if c.ready[*id as usize] { "Ready" } else { "Not ready" }, if c.ready[*id as usize] { green } else { muted }); }
                }
                None => { text(68.0, y, "Open slot", muted); text(470.0, y, "Waiting", muted); }
            }
        }
        let away = roster.iter().filter(|(id, _, _)| c.away(*id)).count();
        let message = if let Some(error) = &c.menu.start_error { error.clone() }
            else if c.away(0) { "Waiting for the host to return to the lobby.".into() }
            else if away > 0 { format!("Waiting for {away} player{} to return to the lobby.", if away == 1 { "" } else { "s" }) }
            else if let Some(error) = c.save_start_error(false) { error }
            else if c.saved_run { "Matching saves. Each player keeps their own loadout.".into() }
            else if !connected { "Leave this lobby to host or join another.".into() }
            else if host && waiting == 0 { "Everyone is ready. Start the run when you're ready.".into() }
            else if host { format!("Waiting for {waiting} player{} to ready up.", if waiting == 1 { "" } else { "s" }) }
            else if c.net.as_ref().is_some_and(|n| c.ready.get(n.my_id as usize).copied().unwrap_or(false)) { "You're ready. Waiting for the host to start.".into() }
            else { "Select Ready when you're ready to start a run.".into() };
        text(52.0, 248.0, c.menu.invite_error.as_deref().unwrap_or(&message), if waiting == 0 && connected { green } else { muted });
    }

    let items = g.get(page, "items");
    let focus = g.num(page, "i_infocus") as i32;
    for i in 0..g.arr_len(items) {
        let item = g.arr_get(items, i);
        let enabled = truthy(&g.get(item, "focmp_enabled"));
        let secondary = truthy(&g.get(item, "focmp_secondary"));
        let selected = focus == i as i32 && enabled;
        let (x1, y1, x2, y2) = (g.num(item, "x1"), g.num(item, "y1"), g.num(item, "x2"), g.num(item, "y2"));
        let role = g.get(item, "focmp_role").as_str().unwrap_or_default();
        if role == "saved" {
            if selected { rect(x1, y1, x2 + 3.0, y2, rgb(28, 42, 43), false); }
            let color = if enabled { white } else { muted };
            let cy = (y1 + y2) / 2.0;
            let box_x = x2 - 14.0;
            rect(box_x, cy - 7.0, x2, cy + 7.0, if enabled { accent } else { muted }, true);
            if c.saved_run {
                g.call("draw_set_color", &[real(if enabled { accent } else { muted })]);
                g.call("draw_line_width", &[real(box_x + 3.0), real(cy), real(box_x + 6.0), real(cy + 3.0), real(2.0)]);
                g.call("draw_line_width", &[real(box_x + 6.0), real(cy + 3.0), real(box_x + 12.0), real(cy - 4.0), real(2.0)]);
            }
            g.call("draw_set_halign", &[real(2.0)]);
            text(box_x - 8.0, cy, "Start from save", color);
            g.call("draw_set_halign", &[real(0.0)]);
            continue;
        }
        if !secondary {
            rect(x1, y1, x2, y2, if selected { accent } else { rgb(17, 26, 29) }, false);
            rect(x1, y1, x2, y2, if enabled { accent } else { rgb(60, 70, 72) }, true);
        }
        let label = g.str_of(&g.get(item, "text"));
        if role == "color_prev" || role == "color_next" {
            // "<  [swatch] Name  >", flush with the panel's left margin. Arrows,
            // swatch and name show the real player colour, past the menu LUT.
            let cx = if role == "color_prev" { MARGIN_X + 2.0 } else { ((x1 + x2) / 2.0).floor() };
            let cy = ((y1 + y2) / 2.0).floor();
            let color = c.net.as_ref().and_then(|n| c.colors.get(n.my_id as usize)).copied().unwrap_or(0);
            let value = if enabled { super::colors::value(color) } else { rgb(92, 104, 105) };
            if selected { rect(x1, y1, x2, y2, rgb(28, 42, 43), false); }
            // The menu font's angle brackets are two pixels of chevron. Draw
            // a solid 5x9 pixel triangle instead, one column at a time.
            for step in 0..5 {
                let x = if role == "color_prev" { cx - 2.0 + step as f64 } else { cx + 2.0 - step as f64 };
                ping_rects.push(PlainRect { x1: x, y1: cy - step as f64, x2: x, y2: cy + step as f64, color: value });
            }
            if enabled && role == "color_prev" {
                color_labels.push(ColorLabel { x: COLOR_NAME_X, y: cy, text: super::colors::name(color).into(), color: value, align: 0.0, font: g.get(page, "font_menu"), chip: Some((COLOR_NAME_X - 14.0, cy)), scale: 1.0 });
            }
            continue;
        }
        g.call("draw_set_halign", &[real(1.0)]);
        text((x1 + x2) / 2.0, (y1 + y2) / 2.0, &label,
            if !enabled { rgb(92, 104, 105) } else if selected && !secondary { rgb(8, 14, 17) } else if secondary { accent } else { white });
        g.call("draw_set_halign", &[real(0.0)]);
    }
    for (name, value) in ["draw_set_color", "draw_set_alpha", "draw_set_font", "draw_set_halign", "draw_set_valign"].into_iter().zip(saved) { g.call(name, &[value]); }
}
