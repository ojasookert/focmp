//! Host-owned team rewards and serialized personal-shop purchases.
use crate::{
    engine::{G, V, boolean, is_struct, real, truthy},
    hooks::ScriptFn,
    net::{Msg, PeerId, Role},
};
use bitcode::{Decode, Encode};
use std::{
    ffi::c_void,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};
const FIELDS: &[&str] = &[
    "points",
    "points_base",
    "points_hits",
    "points_interest",
    "points_level",
    "points_multi",
    "points_overdmg",
    "kill_points",
    "kills",
    "kills_level",
    "total_enemies",
    "total_hp",
    "multiplier",
    "frames_combo_window",
    "damage",
    "damage_level",
    "hits_level",
    "hp_base_value",
];
#[derive(Clone, Debug, Encode, Decode)]
pub struct State {
    pub run: u64,
    pub values: Vec<f64>,
    pub perk_factor: f64,
}
impl State {
    pub fn sane(&self) -> bool {
        self.run != 0
            && self.perk_factor.is_finite() && (1.0..1e9).contains(&self.perk_factor)
            && self.values.len() == FIELDS.len()
            && self.values.iter().all(|x| x.is_finite() && x.abs() < 1e12)
    }
}
fn run() -> u64 {
    super::rooms::RUN_SEED.load(Ordering::Relaxed)
}
fn client() -> bool {
    super::MY_ID.load(Ordering::Relaxed) != 0
}
fn points(g: G) -> Option<V> {
    let p = g.get(g.first("objInventory")?, "points");
    is_struct(&p).then_some(p)
}
pub fn capture(g: G) -> Option<State> {
    let p = points(g)?;
    let state = State {
        run: run(),
        values: FIELDS.iter().map(|f| g.num(p, f)).collect(),
        perk_factor: g.first("objGameProgress").map(|p|g.num(p,"perk_reroll_factor")).unwrap_or(1.0),
    };
    state.sane().then_some(state)
}
pub fn apply(g: G, state: State) {
    if state.run != run() || !state.sane() {
        return;
    }
    if let Some(p)=g.first("objGameProgress") {g.set(p,"perk_reroll_factor",real(state.perk_factor));}
    if let Some(p) = points(g) {
        for (f, v) in FIELDS.iter().zip(state.values) {
            g.set(p, f, real(v));
        }
    }
}
static SLOTS: [AtomicUsize; 11] = [const { AtomicUsize::new(0) }; 11];
static EXECUTING: AtomicBool = AtomicBool::new(false);
static PERK_STEP: AtomicBool = AtomicBool::new(false);
static BLOCK_REROLL: AtomicBool = AtomicBool::new(false);
static CHARGED: AtomicBool = AtomicBool::new(false);
static SEQ: AtomicU64 = AtomicU64::new(0);
#[derive(Clone, Copy, Debug, PartialEq, Encode, Decode)]
pub struct CardOffer {
    pub slot: u8,
    pub cost: f64,
    pub pack: bool,
}
impl CardOffer {
    pub fn sane(self) -> bool { self.slot < 64 && (0.0..1e9).contains(&self.cost) }
}

#[derive(Default)]
struct RewardVisit {
    stage: Option<(u32, u32)>,
    stock: Option<Vec<CardOffer>>,
    pending: Option<(u64, CardOffer)>,
    pack: Option<u64>,
    pack_offer: bool,
}
static VISITS: LazyLock<Mutex<[RewardVisit; 3]>> = LazyLock::new(|| Mutex::new(Default::default()));
static LAST_STOCK: Mutex<Option<(u32, u32)>> = Mutex::new(None);
static ACTIVE_PURCHASE: AtomicU64 = AtomicU64::new(0);
static PACK_PURCHASE: AtomicU64 = AtomicU64::new(0);
static PACK_SHOWN: AtomicU64 = AtomicU64::new(0);
static MONEY_CLAIM: AtomicU64 = AtomicU64::new(0);

// Snapshot the personal native lab grid before a purchase. The host reserves
// the exact slot and price and consumes it once on successful completion.
fn reward_stock(g: G, lab: V, selected: Option<V>) -> (Vec<CardOffer>, Option<u8>) {
    let mut offers = Vec::new();
    let mut selection = None;
    let grid = g.get(lab, "grid");
    for v in 0..g.arr_len(grid).min(8) {
        let row = g.arr_get(grid, v);
        for h in 0..g.arr_len(row).min(8) {
            let spot = g.arr_get(row, h);
            if !is_struct(&spot) || !truthy(&g.get(spot, "active")) { continue; }
            let card = g.get(spot, "card");
            if !is_struct(&card) { continue; }
            let name = g.str_of(&g.get(card, "name"));
            let pack = matches!(name.as_str(), "glitch_normal" | "glitch_mega");
            if !pack && name != "get_money" { continue; }
            let slot = (v * 8 + h) as u8;
            if selected.is_some_and(|p| p.v == spot.v) { selection = Some(slot); }
            let offer = CardOffer { slot, pack, cost: g.num(spot, "cost") * g.num(spot, "discount") };
            if offer.sane() { offers.push(offer); }
        }
    }
    (offers, selection)
}
unsafe extern "C-unwind" fn money_card(s: *mut c_void, o: *mut c_void, r: *mut V, n: i32, a: *mut *mut V) -> *mut V {
    let native: ScriptFn = unsafe { std::mem::transmute(SLOTS[10].load(Ordering::Relaxed)) };
    if client() && run() != 0 {
        let direct = ACTIVE_PURCHASE.load(Ordering::Relaxed);
        let pack = PACK_SHOWN.swap(0, Ordering::Relaxed);
        let id = if direct != 0 { direct } else { pack };
        if id != 0 { MONEY_CLAIM.store(id, Ordering::Relaxed); }
    }
    unsafe { native(s, o, r, n, a) }
}

struct Pending {
    context: usize,
    other: usize,
    id: u64,
    method: V,
    args: V,
    cost: f64,
    room: String,
    level: u32,
    sub: u32,
    requested: bool,
    post: Option<(V, f64)>,
    perk_reroll: bool,
    reward_slot: Option<u8>,
    lab_reroll: bool,
}
static PENDING: LazyLock<Mutex<Option<Pending>>> = LazyLock::new(|| Mutex::new(None));
// One request at a time per player. Reliable transport and monotonically increasing
// IDs prevent repeated clicks/replayed packets from charging twice.
static LAST: LazyLock<Mutex<[u64; 3]>> = LazyLock::new(|| Mutex::new([0; 3]));
static RESERVED: LazyLock<Mutex<[Option<(u64, f64, bool, bool)>; 3]>> = LazyLock::new(|| Mutex::new([None; 3]));
fn charge(g: G, cost: f64) -> bool {
    let Some(p) = points(g) else { return false };
    let cash = g.num(p, "points");
    if !cost.is_finite() || cost < 0.0 || cash < cost {
        return false;
    }
    g.set(p, "points", real(cash - cost));
    true
}
fn queue(
    g: G,
    target: V,
    method: &str,
    n: i32,
    a: *mut *mut V,
    cost: f64,
    s: *mut c_void,
    o: *mut c_void,
) {
    if PENDING.lock().unwrap().is_some() || !cost.is_finite() || cost < 0.0 {
        return;
    }
    let m = g.get(target, method);
    if !truthy(&g.call("is_method", &[m])) {
        return;
    }
    let m = g.call("method", &[target, m]);
    let args = g.call("array_create", &[real(n as f64)]);
    for i in 0..n {
        g.call(
            "array_set",
            &[args, real(i as f64), unsafe { **a.add(i as usize) }],
        );
    }
    let roots = g.call("array_create", &[real(0.0)]);
    g.call("array_push", &[roots, m, args]);
    g.call("variable_global_set", &[g.s("focmp_purchase"), roots]);
    let (level, sub) = super::rooms::level_sub(g);
    *PENDING.lock().unwrap() = Some(Pending {
        context: s as usize,
        other: o as usize,
        id: SEQ.fetch_add(1, Ordering::Relaxed) + 1,
        method: m,
        args,
        cost,
        room: g.room_name(),
        level,
        sub,
        requested: false,
        post: None,
        perk_reroll: method == "reroll_perks",
        lab_reroll: method == "reroll_shop",
        reward_slot: if method == "activate" {
            g.first("objLab").and_then(|lab| reward_stock(g, lab, Some(target)).1)
        } else { None },
    });
}
unsafe extern "C-unwind" fn reward(
    s: *mut c_void,
    o: *mut c_void,
    r: *mut V,
    n: i32,
    a: *mut *mut V,
) -> *mut V {
    unsafe { reward_impl(0, s, o, r, n, a) }
}
unsafe extern "C-unwind" fn add_points(
    s: *mut c_void,
    o: *mut c_void,
    r: *mut V,
    n: i32,
    a: *mut *mut V,
) -> *mut V {
    unsafe { reward_impl(1, s, o, r, n, a) }
}
unsafe fn reward_impl(
    i: usize,
    s: *mut c_void,
    o: *mut c_void,
    r: *mut V,
    n: i32,
    a: *mut *mut V,
) -> *mut V {
    if run() != 0 && client() {
        // Points.add is an expression: lethal hits immediately read its
        // returned .value and .scale for the reward popup. Suppressing its
        // accounting must preserve that return contract (including explosions).
        let result = if i == 0 {
            if let Some(g) = G::new() {
                let mut value = g.global("focmp_no_reward");
                if !is_struct(&value) {
                    value = g.call("json_parse", &[g.s("{\"value\":0,\"scale\":1}")]);
                    g.call("variable_global_set", &[g.s("focmp_no_reward"), value]);
                }
                value
            } else { V::undefined() }
        } else { V::undefined() };
        unsafe { *r = result };
        return r;
    }
    let f: ScriptFn = unsafe { std::mem::transmute(SLOTS[i].load(Ordering::Relaxed)) };
    unsafe { f(s, o, r, n, a) }
}
unsafe extern "C-unwind" fn use_points(
    s: *mut c_void,
    o: *mut c_void,
    r: *mut V,
    n: i32,
    a: *mut *mut V,
) -> *mut V {
    if run() != 0 && EXECUTING.load(Ordering::Relaxed) {
        CHARGED.store(true, Ordering::Relaxed);
        unsafe { *r = V::undefined() };
        return r;
    }
    if run() != 0 && client() && PERK_STEP.load(Ordering::Relaxed) && n > 0 {
        if let Some(g) = G::new() {
            if let Some(menu) = g.first("objSelectPerkGame") {
                let cost = unsafe { (**a).as_f64() }.unwrap_or(-1.0);
                queue(g, menu, "reroll_perks", 0, std::ptr::null_mut(), cost, s, o);
                BLOCK_REROLL.store(true, Ordering::Relaxed);
                unsafe { *r = V::undefined() };
                return r;
            }
        }
    }
    let f: ScriptFn = unsafe { std::mem::transmute(SLOTS[2].load(Ordering::Relaxed)) };
    unsafe { f(s, o, r, n, a) }
}
unsafe extern "C-unwind" fn spot_charge(
    s: *mut c_void,
    o: *mut c_void,
    r: *mut V,
    n: i32,
    a: *mut *mut V,
) -> *mut V {
    let f: ScriptFn = unsafe { std::mem::transmute(SLOTS[3].load(Ordering::Relaxed)) };
    if run() == 0 || n < 1 {
        return unsafe { f(s, o, r, n, a) };
    };
    if EXECUTING.load(Ordering::Relaxed) {
        CHARGED.store(true, Ordering::Relaxed);
        unsafe { *r = boolean(true) };
        return r;
    }
    let Some(g) = G::new() else { return r };
    let cost = unsafe { (**a).as_f64() }.unwrap_or(-1.0);
    if client() {
        queue(
            g,
            V {
                v: s as u64,
                flags: 0,
                kind: crate::gm::KIND_OBJECT,
            },
            "activate",
            0,
            std::ptr::null_mut(),
            cost,
            s,
            o,
        );
        unsafe { *r = boolean(false) }
    } else {
        unsafe { *r = boolean(charge(g, cost)) }
    };
    r
}
macro_rules! purchases{($($i:literal=>$name:ident,$method:literal,$structure:literal),*)=>{$(
    unsafe extern "C-unwind" fn $name(s:*mut c_void,o:*mut c_void,r:*mut V,n:i32,a:*mut *mut V)->*mut V{
        let f:ScriptFn=unsafe{std::mem::transmute(SLOTS[$i].load(Ordering::Relaxed))};
        if run()==0||EXECUTING.load(Ordering::Relaxed){return unsafe{f(s,o,r,n,a)}};
        // Native reroll_shop(true) populates stock for free on entering the
        // laboratory. Only its paid/no-argument variant is a transaction.
        if $i==4 && n>0 && !a.is_null() && truthy(&unsafe{**a}) {return unsafe{f(s,o,r,n,a)}};
        let Some(g)=G::new()else{return r};
        let target=if $structure{V{v:s as u64,flags:0,kind:crate::gm::KIND_OBJECT}}else{unsafe{g.rt.builtin_var_of("id",s)}.unwrap_or_else(V::undefined)};
        let cost=if $structure{g.num(target,"cost")*g.num(target,"discount")}else{g.num(target,"reroll_cost")};
        if client(){queue(g,target,$method,n,a,cost,s,o);unsafe{*r=V::undefined()};return r;}
        // On the host the original native affordability check and debit are atomic.
        unsafe{f(s,o,r,n,a)}
    }
)*}}
purchases!(4=>lab_reroll,"reroll_shop",false,5=>shop_reroll,"reroll",false,6=>pack_buy,"buy",true);
unsafe extern "C-unwind" fn perk_reroll(
    s: *mut c_void,
    o: *mut c_void,
    r: *mut V,
    n: i32,
    a: *mut *mut V,
) -> *mut V {
    if BLOCK_REROLL.load(Ordering::Relaxed) && !EXECUTING.load(Ordering::Relaxed) {
        unsafe { *r = V::undefined() };
        return r;
    }
    let f: ScriptFn = unsafe { std::mem::transmute(SLOTS[7].load(Ordering::Relaxed)) };
    unsafe { f(s, o, r, n, a) }
}
unsafe extern "C-unwind" fn perk_step(s: *mut c_void, o: *mut c_void) {
    let f: unsafe extern "C-unwind" fn(*mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(SLOTS[8].load(Ordering::Relaxed)) };
    let Some(g) = G::new().filter(|_| run() != 0 && client()) else {
        unsafe { f(s, o) };
        return;
    };
    let Some(menu) = (unsafe { g.rt.builtin_var_of("id", s) }) else {
        unsafe { f(s, o) };
        return;
    };
    let Some(progress) = g.first("objGameProgress") else {
        unsafe { f(s, o) };
        return;
    };
    let cost = g.get(menu, "reroll_cost");
    let factor = g.get(progress, "perk_reroll_factor");
    PERK_STEP.store(true, Ordering::Relaxed);
    BLOCK_REROLL.store(false, Ordering::Relaxed);
    unsafe { f(s, o) };
    PERK_STEP.store(false, Ordering::Relaxed);
    if BLOCK_REROLL.swap(false, Ordering::Relaxed) {
        if let Some(p) = PENDING.lock().unwrap().as_mut() {
            p.post = Some((
                menu,
                g.num(menu, "reroll_cost"),
            ));
        }
        g.set(menu, "reroll_cost", cost);
        g.set(progress, "perk_reroll_factor", factor);
    }
}
unsafe extern "C-unwind" fn spot_activate(
    s: *mut c_void,
    o: *mut c_void,
    r: *mut V,
    n: i32,
    a: *mut *mut V,
) -> *mut V {
    let f: ScriptFn = unsafe { std::mem::transmute(SLOTS[9].load(Ordering::Relaxed)) };
    if run() != 0 && client() && !EXECUTING.load(Ordering::Relaxed) {
        if let Some(g) = G::new() {
            let spot = V {
                v: s as u64,
                flags: 0,
                kind: crate::gm::KIND_OBJECT,
            };
            if matches!(g.num(spot, "type") as i32, 1 | 2) && truthy(&g.get(spot, "possible")) {
                // Wait before running native success/failure animations or granting
                // an item. The eventual approved action uses this exact same card.
                queue(
                    g,
                    spot,
                    "activate",
                    n,
                    a,
                    g.num(spot, "cost") * g.num(spot, "discount"),
                    s,
                    o,
                );
                unsafe { *r = boolean(false) };
                return r;
            }
        }
    }
    unsafe { f(s, o, r, n, a) }
}
pub fn peer_left(g: G, peer: PeerId) {
    VISITS.lock().unwrap()[peer as usize] = RewardVisit::default();
    LAST.lock().unwrap()[peer as usize] = 0;
    if let Some((_, cost, _, _)) = RESERVED.lock().unwrap()[peer as usize].take() {
        if let Some(p) = points(g) {
            g.set(p, "points", real(g.num(p, "points") + cost));
        }
    }
}
pub fn install(g: G) {
    let hooks = [
        (
            "gml_Script_anon@7952@Points@gml_Object_objInventory_Other_14",
            reward as *const (),
        ),
        (
            "gml_Script_anon@6151@Points@gml_Object_objInventory_Other_14",
            add_points as *const (),
        ),
        (
            "gml_Script_anon@6043@Points@gml_Object_objInventory_Other_14",
            use_points as *const (),
        ),
        (
            "gml_Script_charge_points@anon@9652@ShopSpot@gml_Object_objLab_Other_10",
            spot_charge as *const (),
        ),
        (
            "gml_Script_anon@2684@gml_Object_objLab_Create_0",
            lab_reroll as *const (),
        ),
        (
            "gml_Script_anon@2870@gml_Object_objShop_Create_0",
            shop_reroll as *const (),
        ),
        (
            "gml_Script_anon@8262@CardPacks@gml_Object_objShop_Create_0",
            pack_buy as *const (),
        ),
        (
            "gml_Script_anon@1333@gml_Object_objSelectPerkGame_Other_4",
            perk_reroll as *const (),
        ),
        (
            "gml_Object_objSelectPerkGame_Step_0",
            perk_step as *const (),
        ),
        (
            "gml_Script_activate@anon@8290@ShopSpot@gml_Object_objLab_Other_10",
            spot_activate as *const (),
        ),
        ("gml_Script_anon@7564@___struct___278@GlitchCards@GlitchCards", money_card as *const ()),
    ];
    for (i, (name, hook)) in hooks.into_iter().enumerate() {
        if SLOTS[i].load(Ordering::Relaxed) == 0 {
            match crate::hooks::install(g.rt, name, hook) {
                Ok(f) => SLOTS[i].store(f as usize, Ordering::SeqCst),
                Err(e) => crate::log(&format!("economy: {e}")),
            }
        }
    }
}
pub fn reset(g: G) {
    *VISITS.lock().unwrap() = Default::default();
    *LAST_STOCK.lock().unwrap() = None;
    for id in [&ACTIVE_PURCHASE, &PACK_PURCHASE, &PACK_SHOWN, &MONEY_CLAIM] { id.store(0, Ordering::Relaxed); }
    *PENDING.lock().unwrap() = None;
    *LAST.lock().unwrap() = [0; 3];
    *RESERVED.lock().unwrap() = [None; 3];
    g.call(
        "variable_global_set",
        &[g.s("focmp_purchase"), V::undefined()],
    );
}
pub fn receive(g: G, c: &super::Coop, from: PeerId, msg: Msg) {
    let Some(net) = &c.net else { return };
    match msg {
        Msg::LabOffers { run: r, level, sub, offers } if net.role == Role::Host && r == run() => {
            if (level, sub) != super::rooms::level_sub(g) || !super::rooms::personal_hub_room(&g.room_name()) { return; }
            let mut visits = VISITS.lock().unwrap();
            let visit = &mut visits[from as usize];
            if visit.stage != Some((level, sub)) {
                *visit = RewardVisit { stage: Some((level, sub)), ..Default::default() };
            }
            if visit.stock.is_none() { visit.stock = Some(offers); }
        }
        Msg::PackOffer { run: r, id, level, sub, shown } if net.role == Role::Host && r == run() => {
            let mut visits = VISITS.lock().unwrap();
            let visit = &mut visits[from as usize];
            if visit.pack == Some(id) && visit.stage == Some((level, sub)) && (level, sub) == super::rooms::level_sub(g) {
                visit.pack_offer = shown;
                if !shown { visit.pack = None; }
            }
        }
        Msg::CardReward { run: r, id } if net.role == Role::Host && r == run() => {
            let mut visits = VISITS.lock().unwrap();
            let visit = &mut visits[from as usize];
            if visit.pack != Some(id) || !visit.pack_offer || visit.stage != Some(super::rooms::level_sub(g)) || c.travel.committed() { return; }
            visit.pack = None;
            visit.pack_offer = false;
            credit_card(g);
        }
        Msg::PurchaseRequest {
            run: r,
            id,
            cost,
            room,
            level,
            sub,
            perk_reroll, reward_slot, lab_reroll,
        } if r == run() && net.role == Role::Host => {
            let mut last = LAST.lock().unwrap();
            if id <= last[from as usize] {
                return;
            }
            last[from as usize] = id;
            let mut reserved = RESERVED.lock().unwrap();
            let host_room = g.room_name();
            // The wallet belongs to the shared run, not the host's current UI.
            // A buyer must still be on a purchase screen in the same hub visit;
            // the host may be choosing a pack card or applying any tool/glitch.
            let purchase_screen = if perk_reroll {
                room == "Room_select_perk_game"
            } else {
                matches!(room.as_str(), "Room_shop" | "Room_hub" | "Room_hub_1")
            };
            let mut visits = VISITS.lock().unwrap();
            let visit = &mut visits[from as usize];
            let offer = visit.stock.as_ref().and_then(|stock| stock.iter().find(|o| Some(o.slot) == reward_slot && o.cost == cost)).copied();
            let denied = if reward_slot.is_some() && (offer.is_none() || visit.stage != Some((level, sub)) || room != "Room_shop") { Some("card offer unavailable") }
                else if reserved[from as usize].is_some() { Some("purchase already reserved") }
                else if c.travel.committed() { Some("shared travel committed") }
                else if !purchase_screen { Some("invalid purchase screen") }
                else if !super::rooms::personal_hub_room(&host_room) { Some("host outside hub visit") }
                else if (level, sub) != super::rooms::level_sub(g) { Some("different stage") }
                else if !charge(g, cost) { Some("insufficient funds or invalid wallet/cost") }
                else { None };
            let ok = denied.is_none();
            if let Some(reason) = denied {
                crate::log(&format!("economy: rejected purchase {id} from peer {from}: {reason} (buyer {room} {level}.{sub}, host {host_room}, cost {cost})"));
            }
            if ok {
                reserved[from as usize] = Some((id, cost, perk_reroll, lab_reroll));
                visit.pending = offer.map(|o| (id, o));
            }
            net.broadcast(Msg::PurchaseResult {
                run: r,
                peer: from,
                id,
                ok,
            });
        }
        Msg::PurchaseResult {
            run: r,
            peer,
            id,
            ok,
        } if r == run() && from == 0 && peer == net.my_id => {
            let pending = {
                let mut p = PENDING.lock().unwrap();
                if p.as_ref().is_some_and(|p| p.id == id) {
                    p.take()
                } else {
                    None
                }
            };
            if let Some(p) = pending {
                let valid =
                    p.room == g.room_name() && (p.level, p.sub) == super::rooms::level_sub(g);
                CHARGED.store(false, Ordering::Relaxed);
                if ok && valid {
                    if let Some(wallet) = points(g) {
                        let cash = g.num(wallet, "points");
                        // Reserved funds count for native affordability checks; the
                        // host has already charged them, so use_points is suppressed.
                        g.set(wallet, "points", real(cash + p.cost));
                        ACTIVE_PURCHASE.store(id, Ordering::Relaxed);
                        EXECUTING.store(true, Ordering::Relaxed);
                        // Tween callbacks need a real calling context as well as
                        // a bound method; a null builtin caller crashes TGMX.
                        if let Some(call) = g.rt.builtin("method_call") {
                            let mut result = V::undefined();
                            let mut argv = [p.method, p.args];
                            unsafe {
                                call(
                                    &mut result,
                                    p.context as *mut c_void,
                                    p.other as *mut c_void,
                                    2,
                                    argv.as_mut_ptr(),
                                )
                            };
                        }
                        EXECUTING.store(false, Ordering::Relaxed);
                        ACTIVE_PURCHASE.store(0, Ordering::Relaxed);
                        if let Some((menu, cost)) = p.post {
                            g.set(menu, "reroll_cost", real(cost));
                            CHARGED.store(true, Ordering::Relaxed);
                        }
                        g.set(wallet, "points", real(cash));
                    }
                }
                let applied = ok && valid && CHARGED.load(Ordering::Relaxed);
                if applied && p.lab_reroll { *LAST_STOCK.lock().unwrap() = None; }
                if applied && p.reward_slot.is_some() { PACK_PURCHASE.store(id, Ordering::Relaxed); }
                net.broadcast(Msg::PurchaseDone {
                    run: r,
                    id,
                    applied,
                    money_card: MONEY_CLAIM.compare_exchange(id, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok(),
                });
                g.call(
                    "variable_global_set",
                    &[g.s("focmp_purchase"), V::undefined()],
                );
            }
        }
        Msg::PurchaseDone {
            run: r,
            id,
            applied, money_card,
        } if r == run() && net.role == Role::Host => {
            let mut reserved = RESERVED.lock().unwrap();
            if let Some((expected, cost, perk_reroll, lab_reroll)) = reserved[from as usize] {
                if id == expected {
                    reserved[from as usize] = None;
                    let mut visits = VISITS.lock().unwrap();
                    let visit = &mut visits[from as usize];
                    if let Some((_, offer)) = visit.pending.take().filter(|(i, _)| *i == id && applied && visit.stage == Some(super::rooms::level_sub(g))) {
                        if let Some(stock) = &mut visit.stock { stock.retain(|o| o.slot != offer.slot); }
                        if offer.pack { visit.pack = Some(id); visit.pack_offer = false; }
                        else if money_card { credit_card(g); }
                    }
                    if applied && lab_reroll { visit.stock = None; }
                    if applied && perk_reroll {
                        if let Some(progress)=g.first("objGameProgress") {
                            // Native perk rerolls double this factor. Apply the
                            // same operation once to the latest shared value.
                            g.set(progress,"perk_reroll_factor",real(g.num(progress,"perk_reroll_factor")*2.0));
                        }
                    }
                    if !applied {
                        if let Some(p) = points(g) {
                            g.set(p, "points", real(g.num(p, "points") + cost));
                        }
                    }
                }
            }
        }
        _ => {}
    }
}
fn credit_card(g: G) {
    if let Some(wallet) = points(g) {
        let args = g.call("array_create", &[real(1.0), real(5000.0)]);
        g.call("method_call", &[g.get(wallet, "add_points"), args]);
    }
}
pub fn tick(g: G, c: &super::Coop) {
    if run() == 0 {
        return;
    }
    let Some(net) = &c.net else { return };
    if client() {
        let (level, sub) = super::rooms::level_sub(g);
        if g.room_name() == "Room_shop" {
            let mut last = LAST_STOCK.lock().unwrap();
            if *last != Some((level, sub)) {
                if let Some(lab) = g.first("objLab") {
                    let (offers, _) = reward_stock(g, lab, None);
                    net.broadcast(Msg::LabOffers { run: run(), level, sub, offers });
                    *last = Some((level, sub));
                }
            }
        }
        let id = PACK_PURCHASE.load(Ordering::Relaxed);
        if id != 0 && g.room_name() == "Room_select_tool" {
            if let Some(menu) = g.first("objToolCards") {
                let rows = g.get(menu, "rows");
                if g.arr_len(rows) == 0 { return; }
                let shown = (0..g.arr_len(rows)).any(|i| {
                    let card = g.get(g.arr_get(rows, i), "card");
                    is_struct(&card) && g.str_of(&g.get(card, "name")) == "get_money"
                });
                net.broadcast(Msg::PackOffer { run: run(), id, level, sub, shown });
                if shown {
                    PACK_SHOWN.store(id, Ordering::Relaxed);
                }
                PACK_PURCHASE.store(0, Ordering::Relaxed);
            }
        } else if g.room_name() != "Room_select_tool" {
            let declined = PACK_SHOWN.swap(0, Ordering::Relaxed);
            if declined != 0 {
                net.broadcast(Msg::PackOffer { run: run(), id: declined, level, sub, shown: false });
            }
        }
        let claim = MONEY_CLAIM.swap(0, Ordering::Relaxed);
        if claim != 0 { net.broadcast(Msg::CardReward { run: run(), id: claim }); }
    }
    let request = {
        let mut p = PENDING.lock().unwrap();
        p.as_mut().filter(|p| !p.requested).map(|p| {
            p.requested = true;
            Msg::PurchaseRequest {
                run: run(),
                id: p.id,
                cost: p.cost,
                room: p.room.clone(),
                level: p.level,
                sub: p.sub,
                perk_reroll: p.perk_reroll,
                reward_slot: p.reward_slot,
                lab_reroll: p.lab_reroll,
            }
        })
    };
    if let Some(msg) = request {
        net.broadcast(msg);
    }
    let _ = g;
}
pub fn describe(g: G) -> String {
    format!(
        "team cash {}, pending purchase {}, reservations {:?}",
        points(g).map(|p| g.num(p, "points")).unwrap_or(0.0),
        PENDING.lock().unwrap().as_ref().map(|p| p.id).unwrap_or(0),
        *RESERVED.lock().unwrap()
    )
}

pub fn busy(g:G)->bool{PENDING.lock().unwrap().is_some()||RESERVED.lock().unwrap().iter().any(Option::is_some)||g.first("objLab").is_some_and(|p|truthy(&g.get(p,"buying")))}

pub fn local_purchase_pending()->bool{PENDING.lock().unwrap().is_some()}
