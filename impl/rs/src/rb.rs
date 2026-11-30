//! Default pipeline. Three partition-local passes on plain threads:
//! 1. parse events into 28-byte records scattered by event id (links and union-find meanwhile),
//! 2. dedup each event-id partition in a cache-sized table, resolve users to persons, scatter by
//!    person; parse clicks and scatter them by person too,
//! 3. per person partition: sort, sessionize, credit, assists, user_daily rows and campaign counts.
//! `run` returns false (and touches nothing) when the input needs the old path: SHOP_OLD set, more
//! than 256 categories, or a window too wide for u32 millisecond times.

use super::*;
use std::sync::{Barrier, Mutex, OnceLock};

const NONE: u32 = u32::MAX;

/// One event copy. `ts` is ms since `cb` (window start - 7 days), NONE when the copy is invalid
/// (user, ts, type, product, price or late). `user` is the pack6 value or `pack(bytes) | HBIT`.
/// `ing` is ingest seconds since window start + 2^31. `pc` is price | category << 24.
#[derive(Clone, Copy)]
#[repr(C, packed(4))]
struct ERec {
    eid: u64,
    user: u64,
    ts: u32,
    ing: u32,
    pc: u32,
}

/// A surviving event of a person. `nm` is the name ref of an unlinked hashed user, else 0.
#[derive(Clone, Copy)]
struct PRec {
    rep: u64,
    nm: u64,
    ts: u32,
    pc: u32,
}

/// A valid click of a person (`rep` holds the user key until it is resolved).
#[derive(Clone, Copy)]
struct CRec {
    rep: u64,
    cid: u64,
    ts: u32,
    camp: u32,
}

#[derive(Clone, Copy)]
struct Slot {
    key: u64,
    ing: u32,
    r: u32,
}

struct Ctx {
    rs: RandomState,
    ws: i64,
    we: i64,
    cb: i64,
    prod: IdLookup,
    unknown: u32,
    camp: IdLookup,
    ncamp: usize,
    d0: i64,
    nd: usize,
}

/// User key -> person key (the key of the person's byte-smallest id), for linked ids only.
struct LinkTab {
    slots: Vec<[u64; 2]>,
    mask: usize,
    names: Vec<(u64, u64)>,
}

impl LinkTab {
    #[inline(always)]
    fn at(&self, k: u64) -> *const [u64; 2] {
        unsafe { self.slots.as_ptr().add(mix(k) as usize & self.mask) }
    }
    #[inline(always)]
    fn get(&self, k: u64) -> Option<u64> {
        let mut j = mix(k) as usize & self.mask;
        loop {
            let s = unsafe { *self.slots.get_unchecked(j) };
            if s[0] == u64::MAX {
                return None;
            }
            if s[0] == k {
                return Some(s[1]);
            }
            j = (j + 1) & self.mask;
        }
    }
}

#[inline(always)]
fn find(par: &mut [u32], mut x: u32) -> u32 {
    unsafe {
        loop {
            let p = *par.get_unchecked(x as usize);
            if p == x {
                return x;
            }
            let g = *par.get_unchecked(p as usize);
            *par.get_unchecked_mut(x as usize) = g;
            x = g;
        }
    }
}

fn build_links(dir: &Path, rs: &RandomState) -> LinkTab {
    let files = csv_files_in(dir, false);
    let mut pairs: Vec<[u64; 4]> = vec![];
    for c in all_chunks(&files, CHUNK) {
        scan::<2>(c, |&[a, b]| {
            if !a.is_empty() && !b.is_empty() {
                pairs.push([ukey(rs, a), pack(a), ukey(rs, b), pack(b)]);
            }
        });
    }
    let cap = (pairs.len() * 8 / 3 + 16).next_power_of_two();
    let mask = cap - 1;
    let mut slots = vec![[u64::MAX, 0u64]; cap];
    let mut keys: Vec<u64> = Vec::with_capacity(pairs.len() * 3 / 2);
    let mut refs: Vec<u64> = Vec::with_capacity(pairs.len() * 3 / 2);
    let mut par: Vec<u32> = Vec::with_capacity(pairs.len() * 3 / 2);
    let mut sz: Vec<u32> = Vec::with_capacity(pairs.len() * 3 / 2);
    const PD: usize = 12;
    let n = pairs.len();
    for i in 0..n {
        if i + PD < n {
            let e = &pairs[i + PD];
            prefetch(&slots[mix(e[0]) as usize & mask]);
            prefetch(&slots[mix(e[2]) as usize & mask]);
        }
        let e = pairs[i];
        let mut nd = [0u32; 2];
        for s in 0..2 {
            let (k, r) = (e[2 * s], e[2 * s + 1]);
            let mut j = mix(k) as usize & mask;
            nd[s] = loop {
                let sl = &mut slots[j];
                if sl[0] == u64::MAX {
                    let id = keys.len() as u32;
                    *sl = [k, id as u64];
                    keys.push(k);
                    refs.push(r);
                    par.push(id);
                    sz.push(1);
                    break id;
                }
                if sl[0] == k {
                    break sl[1] as u32;
                }
                j = (j + 1) & mask;
            };
        }
        let a = find(&mut par, nd[0]);
        let b = find(&mut par, nd[1]);
        if a != b {
            let (big, small) = if sz[a as usize] >= sz[b as usize] { (a, b) } else { (b, a) };
            par[small as usize] = big;
            sz[big as usize] += sz[small as usize];
        }
    }
    let nn = keys.len();
    let mut best = vec![NONE; nn];
    for i in 0..nn {
        let r = find(&mut par, i as u32);
        par[i] = r;
        let b = best[r as usize];
        if b == NONE || unpack(refs[i]) < unpack(refs[b as usize]) {
            best[r as usize] = i as u32;
        }
    }
    let mut names = vec![];
    for i in 0..nn {
        if par[i] == i as u32 {
            let b = best[i] as usize;
            if keys[b] & HBIT != 0 {
                names.push((keys[b], refs[b]));
            }
        }
    }
    for sl in slots.iter_mut() {
        if sl[0] != u64::MAX {
            let nd = sl[1] as usize;
            sl[1] = keys[best[par[nd] as usize] as usize];
        }
    }
    LinkTab { slots, mask, names }
}

#[inline(never)]
fn parse_events(c: B, x: &Ctx, sh1: u32, tc: &mut TsCache, tc2: &mut TsCache, out: &mut [Vec<ERec>]) {
    let ws_s = x.ws.div_euclid(1000);
    scan7(c, |f| {
        let [eid, uid, ts, ing, et, pid, pr] = *f;
        if eid.is_empty() {
            return;
        }
        let key = ukey(&x.rs, eid);
        let ingm = ts_fast(ing, tc2).unwrap_or(i64::MAX / 4);
        let ings = (ingm.div_euclid(1000) - ws_s + (1i64 << 31)).clamp(0, u32::MAX as i64) as u32;
        let mut t = NONE;
        let mut user = 0u64;
        let mut pcv = 0u32;
        if !uid.is_empty() && !pid.is_empty() {
            let code = et_code(et);
            if code != 0 {
                if let Some(tm) = ts_fast(ts, tc) {
                    if tm >= x.ws && tm < x.we && ingm - tm <= DAY {
                        let price = if code == 2 { parse_price(pr) } else { Some(0) };
                        if let Some(p) = price {
                            t = (tm - x.cb) as u32;
                            // only a priced purchase ever reads its category
                            pcv = if p > 0 { p | (x.prod.get(pid).unwrap_or(x.unknown) << 24) } else { 0 };
                            user = match pack6(uid) {
                                Some(k) => k,
                                None => pack(uid) | HBIT,
                            };
                        }
                    }
                }
            }
        }
        let p = (mix(key) >> sh1) as usize;
        unsafe { out.get_unchecked_mut(p) }.push(ERec { eid: key, user, ts: t, ing: ings, pc: pcv });
    });
}

/// Dedup one event-id partition (min ingest wins), resolve the kept valid copies to persons.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn dedup_part(
    parts: &[Vec<ERec>],
    x: &Ctx,
    link: &LinkTab,
    sh2: u32,
    tab: &mut Vec<Slot>,
    win: &mut Vec<(u64, u64, u32, u32)>,
    out: &mut [Vec<PRec>],
) {
    let n: usize = parts.iter().map(|v| v.len()).sum();
    if n == 0 {
        return;
    }
    win.clear();
    let mut keep = |r: &ERec| {
        if r.ts == NONE {
            return;
        }
        let u = r.user;
        if u & HBIT != 0 {
            let rf = u & !HBIT;
            win.push((x.rs.hash_one(unpack(rf)) | HBIT, rf, r.ts, r.pc));
        } else {
            win.push((u, 0, r.ts, r.pc));
        }
    };
    // r packs src (8 bits) and index (24 bits); parts that do not fit take the map path
    let narrow = parts.len() < 255 && parts.iter().all(|v| v.len() < 1 << 24);
    if narrow {
        let cap = (n * 2).next_power_of_two();
        let mask = cap - 1;
        tab.clear();
        tab.resize(cap, Slot { key: 0, ing: 0, r: NONE });
        for (src, v) in parts.iter().enumerate() {
            for (i, r) in v.iter().enumerate() {
                let k = r.eid;
                let ing = r.ing;
                let mut j = mix(k) as usize & mask;
                loop {
                    let s = unsafe { tab.get_unchecked_mut(j) };
                    if s.r == NONE {
                        *s = Slot { key: k, ing, r: ((src as u32) << 24) | i as u32 };
                        break;
                    }
                    if s.key == k {
                        if ing < s.ing {
                            s.ing = ing;
                            s.r = ((src as u32) << 24) | i as u32;
                        }
                        break;
                    }
                    j = (j + 1) & mask;
                }
            }
        }
        for s in tab.iter() {
            if s.r != NONE {
                // src < 255 and i < 2^24 were checked above
                let r = unsafe { parts.get_unchecked((s.r >> 24) as usize).get_unchecked((s.r & 0xFF_FFFF) as usize) };
                keep(r);
            }
        }
    } else {
        let mut best: AHashMap<u64, (u32, usize, usize)> = AHashMap::with_capacity(n);
        for (src, v) in parts.iter().enumerate() {
            for (i, r) in v.iter().enumerate() {
                let e = best.entry(r.eid).or_insert((r.ing, src, i));
                if r.ing < e.0 {
                    *e = (r.ing, src, i);
                }
            }
        }
        for &(_, src, i) in best.values() {
            keep(&parts[src][i]);
        }
    }
    let m = win.len();
    const PD: usize = 16;
    for i in 0..m {
        if i + PD < m {
            prefetch(link.at(win[i + PD].0));
        }
        let (k, nm, ts, pc) = win[i];
        let (rep, nm) = match link.get(k) {
            Some(r) => (r, 0),
            None => (k, nm),
        };
        let q = (mix(rep) >> sh2) as usize;
        unsafe { out.get_unchecked_mut(q) }.push(PRec { rep, nm, ts, pc });
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn parse_clicks_rb(c: B, x: &Ctx, link: &LinkTab, sh2: u32, tc: &mut TsCache, buf: &mut Vec<CRec>, out: &mut [Vec<CRec>]) {
    buf.clear();
    scan4(c, |&[cid, uid, cmp, ts]| {
        if cid.is_empty() || uid.is_empty() {
            return;
        }
        let Some(ci) = x.camp.get(cmp) else { return };
        let Some(t) = ts_fast(ts, tc) else { return };
        if t < x.cb || t >= x.we {
            return;
        }
        buf.push(CRec { rep: ukey(&x.rs, uid), cid: pack(cid), ts: (t - x.cb) as u32, camp: ci });
    });
    let n = buf.len();
    const PD: usize = 16;
    for i in 0..n {
        if i + PD < n {
            prefetch(link.at(buf[i + PD].rep));
        }
        let mut r = buf[i];
        if let Some(rep) = link.get(r.rep) {
            r.rep = rep;
        }
        unsafe { out.get_unchecked_mut((mix(r.rep) >> sh2) as usize) }.push(r);
    }
}

#[derive(Clone, Copy)]
struct Clk {
    ts: u32,
    camp: u32,
    cid: u64,
}

struct Sess {
    map: Vec<(u64, u32)>,
    reps: Vec<u64>,
    nms: Vec<u64>,
    off: Vec<u32>,
    eidx: Vec<u32>,
    evs: Vec<u64>,
    coff: Vec<u32>,
    cidx: Vec<u32>,
    clk: Vec<Clk>,
    camp_cnt: Vec<u32>,
    camp_pos: Vec<u32>,
    active: Vec<u32>,
    catrev: [u64; 256],
    touched: Vec<u32>,
    acc: Vec<[u64; 4]>,
    ud: Vec<UD>,
    names: Vec<(u64, u64)>,
}

impl Sess {
    fn new(x: &Ctx) -> Self {
        let nc = x.ncamp + 1;
        Sess {
            map: vec![],
            reps: vec![],
            nms: vec![],
            off: vec![],
            eidx: vec![],
            evs: vec![],
            coff: vec![],
            cidx: vec![],
            clk: vec![],
            camp_cnt: vec![0; nc],
            camp_pos: vec![0; nc],
            active: vec![],
            catrev: [0; 256],
            touched: vec![],
            acc: vec![[0; 4]; nc * x.nd],
            ud: vec![],
            names: vec![],
        }
    }

    #[inline(never)]
    fn part(&mut self, evp: &[Vec<PRec>], ckp: &[Vec<CRec>], x: &Ctx) {
        let ne: usize = evp.iter().map(|v| v.len()).sum();
        if ne == 0 {
            return;
        }
        let cap = (ne * 2).next_power_of_two();
        let mask = cap - 1;
        self.map.clear();
        self.map.resize(cap, (0, NONE));
        self.reps.clear();
        self.nms.clear();
        self.off.clear();
        self.eidx.clear();
        for v in evp {
            for r in v {
                let mut j = mix(r.rep) as usize & mask;
                let id = loop {
                    let s = unsafe { self.map.get_unchecked_mut(j) };
                    if s.1 == NONE {
                        let id = self.reps.len() as u32;
                        *s = (r.rep, id);
                        self.reps.push(r.rep);
                        self.nms.push(r.nm);
                        self.off.push(0);
                        break id;
                    }
                    if s.0 == r.rep {
                        break s.1;
                    }
                    j = (j + 1) & mask;
                };
                self.off[id as usize] += 1;
                self.eidx.push(id);
            }
        }
        let np = self.reps.len();
        // exclusive prefix sums; off[np] = ne
        let mut acc = 0u32;
        for o in self.off.iter_mut() {
            let c = *o;
            *o = acc;
            acc += c;
        }
        self.off.push(acc);
        self.evs.clear();
        self.evs.resize(ne, 0);
        {
            let mut cur: Vec<u32> = self.off[..np].to_vec();
            let mut k = 0;
            for v in evp {
                for r in v {
                    let id = self.eidx[k] as usize;
                    k += 1;
                    let d = cur[id] as usize;
                    cur[id] += 1;
                    self.evs[d] = ((r.ts as u64) << 32) | r.pc as u64;
                }
            }
        }
        // clicks of the persons with events
        self.coff.clear();
        self.coff.resize(np + 1, 0);
        self.cidx.clear();
        let mut nc = 0usize;
        for v in ckp {
            for r in v {
                let mut j = mix(r.rep) as usize & mask;
                let id = loop {
                    let s = unsafe { *self.map.get_unchecked(j) };
                    if s.1 == NONE {
                        break NONE;
                    }
                    if s.0 == r.rep {
                        break s.1;
                    }
                    j = (j + 1) & mask;
                };
                if id != NONE {
                    self.coff[id as usize] += 1;
                    nc += 1;
                }
                self.cidx.push(id);
            }
        }
        let mut a = 0u32;
        for o in self.coff.iter_mut() {
            let c = *o;
            *o = a;
            a += c;
        }
        self.clk.clear();
        self.clk.resize(nc, Clk { ts: 0, camp: 0, cid: 0 });
        if nc > 0 {
            let mut cur: Vec<u32> = self.coff[..np].to_vec();
            let mut k = 0;
            for v in ckp {
                for r in v {
                    let id = self.cidx[k];
                    k += 1;
                    if id != NONE {
                        let d = cur[id as usize] as usize;
                        cur[id as usize] += 1;
                        self.clk[d] = Clk { ts: r.ts, camp: r.camp, cid: r.cid };
                    }
                }
            }
        }
        let mut evs = std::mem::take(&mut self.evs);
        let mut clk = std::mem::take(&mut self.clk);
        for p in 0..np {
            self.person(p, x, &mut evs, &mut clk);
        }
        self.evs = evs;
        self.clk = clk;
    }

    #[inline(always)]
    fn person(&mut self, p: usize, x: &Ctx, evs: &mut [u64], clk: &mut [Clk]) {
        let (e0, e1) = (self.off[p] as usize, self.off[p + 1] as usize);
        let (c0, c1) = (self.coff[p] as usize, self.coff[p + 1] as usize);
        let rep = self.reps[p];
        if rep & HBIT != 0 && self.nms[p] != 0 {
            self.names.push((rep, self.nms[p]));
        }
        let ev = &mut evs[e0..e1];
        if ev.len() > 1 {
            ev.sort_unstable();
        }
        let ck = &mut clk[c0..c1];
        if ck.len() > 1 {
            ck.sort_unstable_by(|a, b| a.ts.cmp(&b.ts).then_with(|| unpack(b.cid).cmp(unpack(a.cid))));
        }
        let ev = &evs[e0..e1];
        let ck = &clk[c0..c1];
        let nd = x.nd;
        let organic = x.ncamp;
        let (mut lo, mut hi) = (0usize, 0usize);
        let mut cur_day = i64::MIN;
        let (mut ds, mut de, mut dr) = (0u32, 0u32, 0u64);
        let m = ev.len();
        let mut i = 0;
        while i < m {
            let s = (ev[i] >> 32) as u32;
            let mut prev = s;
            let mut j = i;
            let day = (s as i64 + x.cb).div_euclid(DAY);
            if day != cur_day {
                if cur_day != i64::MIN {
                    self.flush(rep, cur_day, ds, de, dr);
                }
                cur_day = day;
                ds = 0;
                de = 0;
                dr = 0;
            }
            let mut rev = 0u64;
            while j < m {
                let t = (ev[j] >> 32) as u32;
                if t - prev > GAP as u32 {
                    break;
                }
                prev = t;
                let pc = ev[j] as u32;
                let price = (pc & 0xFF_FFFF) as u64;
                if price > 0 {
                    rev += price;
                    let c = (pc >> 24) as usize;
                    if self.catrev[c] == 0 {
                        self.touched.push(c as u32);
                    }
                    self.catrev[c] += price;
                }
                j += 1;
            }
            ds += 1;
            de += (j - i) as u32;
            dr += rev;
            // clicks with s - WEEK <= ts <= s
            while hi < ck.len() && ck[hi].ts <= s {
                let c = ck[hi].camp as usize;
                if self.camp_cnt[c] == 0 {
                    self.camp_pos[c] = self.active.len() as u32;
                    self.active.push(c as u32);
                }
                self.camp_cnt[c] += 1;
                hi += 1;
            }
            let lim = s - WEEK as u32;
            while lo < hi && ck[lo].ts < lim {
                let c = ck[lo].camp as usize;
                self.camp_cnt[c] -= 1;
                if self.camp_cnt[c] == 0 {
                    let pos = self.camp_pos[c] as usize;
                    let last = self.active.pop().unwrap();
                    if last as usize != c {
                        self.active[pos] = last;
                        self.camp_pos[last as usize] = pos as u32;
                    }
                }
                lo += 1;
            }
            let di = (day - x.d0) as usize;
            let credit = if hi > lo { ck[hi - 1].camp as usize } else { organic };
            let a = &mut self.acc[credit * nd + di];
            a[0] += 1;
            a[1] += (rev > 0) as u64;
            a[2] += rev;
            for &c in &self.active {
                self.acc[c as usize * nd + di][3] += 1;
            }
            i = j;
        }
        if cur_day != i64::MIN {
            self.flush(rep, cur_day, ds, de, dr);
        }
        for &c in &self.active {
            self.camp_cnt[c as usize] = 0;
        }
        self.active.clear();
    }

    #[inline(always)]
    fn flush(&mut self, rep: u64, day: i64, ds: u32, de: u32, dr: u64) {
        let mut top = u32::MAX;
        let mut bv = 0u64;
        for &c in &self.touched {
            let v = self.catrev[c as usize];
            if v > bv || (v == bv && c < top) {
                bv = v;
                top = c;
            }
            self.catrev[c as usize] = 0;
        }
        self.touched.clear();
        self.ud.push(UD { key: rep, day: day as i32, sessions: ds, events: de, rev: dr, top });
    }
}

fn add_sizes<T>(sizes: &Mutex<Vec<usize>>, parts: &[Vec<T>]) {
    let mut s = sizes.lock().unwrap();
    if s.len() < parts.len() {
        s.resize(parts.len(), 0);
    }
    for (a, v) in s.iter_mut().zip(parts) {
        *a += v.len();
    }
}

fn log2(n: usize) -> u32 {
    n.trailing_zeros()
}

pub(super) fn run() -> bool {
    if std::env::var_os("SHOP_OLD").is_some() {
        return false;
    }
    let data_s = std::env::var("DATA_DIR").unwrap_or_else(|_| "/data".into());
    let out_s = std::env::var("OUTPUT_DIR").unwrap_or_else(|_| "/output".into());
    let data = Path::new(&data_s);
    let outd = Path::new(&out_s);
    let mf = std::fs::read_to_string(data.join("manifest.json")).unwrap_or_default();
    let ws = manifest_ts(&mf, "window_start").unwrap_or(0);
    let we = manifest_ts(&mf, "window_end").unwrap_or(0);
    if we <= ws || we - ws + WEEK >= (1i64 << 32) - 1 {
        return false;
    }
    // products
    let mut prod_raw: Vec<(B, B)> = vec![];
    if let Some(f) = leak_file(&data.join("products.csv")) {
        for c in chunks(f, CHUNK) {
            scan::<2>(c, |&[p, c]| prod_raw.push((p, c)));
        }
    }
    let mut cat_names: Vec<B> = prod_raw.iter().map(|x| x.1).collect();
    cat_names.push(b"unknown");
    cat_names.sort();
    cat_names.dedup();
    if cat_names.len() > 256 {
        return false;
    }
    hpa::init();
    let timing = std::env::var("SHOP_TIMING").is_ok();
    TIMING.store(timing, Relaxed);
    let t0 = std::time::Instant::now();
    let tick = |s: &str| {
        if timing {
            eprintln!("[{:.3}s] {}", t0.elapsed().as_secs_f64(), s);
        }
        hpa::diag(s);
    };
    let unknown = cat_names.binary_search(&(b"unknown" as B)).unwrap() as u32;
    let mut prod_items: Vec<(B, u32)> = vec![];
    {
        let mut seen: AHashMap<B, usize> = AHashMap::new();
        for &(p, c) in &prod_raw {
            let cat = cat_names.binary_search(&c).unwrap() as u32;
            match seen.get(p) {
                Some(&i) => prod_items[i].1 = cat,
                None => {
                    seen.insert(p, prod_items.len());
                    prod_items.push((p, cat));
                }
            }
        }
    }
    let prod = IdLookup::new(b"p", &prod_items);
    // campaigns
    let mut camp_items: Vec<(B, u32)> = vec![];
    let mut camp_names: Vec<B> = vec![];
    let mut channels: Vec<B> = vec![];
    if let Some(f) = leak_file(&data.join("campaigns.csv")) {
        let mut seen: AHashMap<B, u32> = AHashMap::new();
        for c in chunks(f, CHUNK) {
            scan::<2>(c, |&[id, ch]| {
                if !seen.contains_key(id) {
                    seen.insert(id, camp_names.len() as u32);
                    camp_items.push((id, camp_names.len() as u32));
                    camp_names.push(id);
                    channels.push(ch);
                }
            });
        }
    }
    let camp = IdLookup::new(b"c_", &camp_items);
    let ncamp = camp_names.len();
    camp_names.push(b"organic");
    channels.push(b"organic");
    let d0 = ws.div_euclid(DAY);
    let nd = ((we - 1).div_euclid(DAY) - d0 + 1) as usize;
    let x = Ctx { rs: hasher(), ws, we, cb: ws - WEEK, prod, unknown, camp, ncamp, d0, nd };
    let nt: usize = std::env::var("NCPU")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4))
        .min(255);
    let ev_files = csv_files_in(&data.join("events"), false);
    let ev_bytes: usize = ev_files.iter().map(|f| f.len()).sum();
    let ev_chunks = all_chunks(&ev_files, 2 * CHUNK);
    let ck_chunks = all_chunks(&csv_files_in(&data.join("clicks"), false), CHUNK);
    let np1 = (ev_bytes / 64 / 16384).next_power_of_two().clamp(2, 1 << 14);
    let sh1 = 64 - log2(np1);
    tick("setup");

    let link: OnceLock<LinkTab> = OnceLock::new();
    let ev_out: Vec<Mutex<Vec<Vec<ERec>>>> = (0..nt).map(|_| Mutex::new(vec![])).collect();
    let pe_out: Vec<Mutex<Vec<Vec<PRec>>>> = (0..nt).map(|_| Mutex::new(vec![])).collect();
    let pc_out: Vec<Mutex<Vec<Vec<CRec>>>> = (0..nt).map(|_| Mutex::new(vec![])).collect();
    let next: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
    let bar = Barrier::new(nt);
    let ev_total = AtomicUsize::new(0);
    let sizes: Mutex<Vec<usize>> = Mutex::new(vec![]);
    let per1 = ev_bytes / 64 / nt / np1 + 16;
    let links_dir = data.join("links");

    let res: Vec<Sess> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..nt)
            .map(|w| {
                let (x, link, ev_out, pe_out, pc_out, next, bar, tick) = (&x, &link, &ev_out, &pe_out, &pc_out, &next, &bar, &tick);
                let (ev_total, sizes) = (&ev_total, &sizes);
                let (ev_chunks, ck_chunks, links_dir) = (&ev_chunks, &ck_chunks, &links_dir);
                std::thread::Builder::new()
                    .stack_size(8 << 20)
                    .spawn_scoped(sc, move || {
                        let mut tc = TsCache::new();
                        let mut tc2 = TsCache::new();
                        let mut out: Vec<Vec<ERec>> = (0..np1).map(|_| Vec::with_capacity(per1)).collect();
                        if w == 0 {
                            let _ = link.set(build_links(links_dir, &x.rs));
                            tick("links done");
                        }
                        loop {
                            let i = next[0].fetch_add(1, Relaxed);
                            if i >= ev_chunks.len() {
                                break;
                            }
                            parse_events(ev_chunks[i], x, sh1, &mut tc, &mut tc2, &mut out);
                        }
                        ev_total.fetch_add(out.iter().map(|v| v.len()).sum::<usize>(), Relaxed);
                        *ev_out[w].lock().unwrap() = out;
                        if bar.wait().is_leader() {
                            tick("events parsed");
                        }
                        // dedup by event id, resolve persons
                        let total: usize = ev_total.load(Relaxed);
                        let np2 = (total / 16384).next_power_of_two().clamp(2, 1 << 14);
                        let sh2 = 64 - log2(np2);
                        let link = link.get().unwrap();
                        let per2 = total / nt / np2 + 16;
                        let mut pout: Vec<Vec<PRec>> = (0..np2).map(|_| Vec::with_capacity(per2)).collect();
                        let mut tab: Vec<Slot> = vec![];
                        let mut win = vec![];
                        let mut parts: Vec<Vec<ERec>> = Vec::with_capacity(nt);
                        loop {
                            let p = next[1].fetch_add(1, Relaxed);
                            if p >= np1 {
                                break;
                            }
                            parts.clear();
                            for m in ev_out.iter() {
                                parts.push(std::mem::take(&mut m.lock().unwrap()[p]));
                            }
                            dedup_part(&parts, x, link, sh2, &mut tab, &mut win, &mut pout);
                        }
                        drop(parts);
                        drop(tab);
                        add_sizes(sizes, &pout);
                        *pe_out[w].lock().unwrap() = pout;
                        if bar.wait().is_leader() {
                            tick("dedup done");
                        }
                        // clicks
                        let mut cout: Vec<Vec<CRec>> = (0..np2).map(|_| vec![]).collect();
                        let mut buf = vec![];
                        loop {
                            let i = next[2].fetch_add(1, Relaxed);
                            if i >= ck_chunks.len() {
                                break;
                            }
                            parse_clicks_rb(ck_chunks[i], x, link, sh2, &mut tc, &mut buf, &mut cout);
                        }
                        add_sizes(sizes, &cout);
                        *pc_out[w].lock().unwrap() = cout;
                        if bar.wait().is_leader() {
                            tick("clicks parsed");
                        }
                        // sessions, largest partitions first
                        // sizes are final after the barrier; every worker derives the same order
                        let size = sizes.lock().unwrap().clone();
                        let mut order: Vec<u32> = (0..np2 as u32).collect();
                        order.sort_unstable_by_key(|&q| (std::cmp::Reverse(size[q as usize]), q));
                        let mut ss = Sess::new(x);
                        let mut evp: Vec<Vec<PRec>> = Vec::with_capacity(nt);
                        let mut ckp: Vec<Vec<CRec>> = Vec::with_capacity(nt);
                        loop {
                            let k = next[3].fetch_add(1, Relaxed);
                            if k >= np2 {
                                break;
                            }
                            let q = order[k] as usize;
                            evp.clear();
                            ckp.clear();
                            for m in pe_out.iter() {
                                evp.push(std::mem::take(&mut m.lock().unwrap()[q]));
                            }
                            for m in pc_out.iter() {
                                ckp.push(std::mem::take(&mut m.lock().unwrap()[q]));
                            }
                            ss.part(&evp, &ckp, x);
                        }
                        ss
                    })
                    .unwrap()
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    tick("sessionized");

    // campaign rows
    let nc = ncamp + 1;
    let mut acc = vec![[0u64; 4]; nc * nd];
    for s in &res {
        for (a, b) in acc.iter_mut().zip(s.acc.iter()) {
            for k in 0..4 {
                a[k] += b[k];
            }
        }
    }
    let mut rows: Vec<(u32, i32, [u64; 4])> = vec![];
    for c in 0..nc {
        for di in 0..nd {
            let a = acc[c * nd + di];
            if a[0] > 0 || a[3] > 0 {
                rows.push((c as u32, (d0 + di as i64) as i32, a));
            }
        }
    }
    // names of hashed persons
    let link = link.into_inner().unwrap();
    let mut names = Names { sh: (0..NSH).map(|_| AHashMap::new()).collect() };
    {
        let srcs: Vec<&Vec<(u64, u64)>> = std::iter::once(&link.names).chain(res.iter().map(|s| &s.names)).collect();
        let nn: usize = srcs.iter().map(|v| v.len()).sum();
        if nn > 0 {
            let srcs = &srcs;
            std::thread::scope(|sc| {
                for (w, chunk) in names.sh.chunks_mut(NSH.div_ceil(nt)).enumerate() {
                    let base = w * NSH.div_ceil(nt);
                    sc.spawn(move || {
                        let lo = base;
                        let hi = base + chunk.len();
                        for v in srcs.iter() {
                            for &(k, r) in v.iter() {
                                let s = nsh(k);
                                if s >= lo && s < hi {
                                    chunk[s - lo].insert(k, r);
                                }
                            }
                        }
                    });
                }
            });
        }
    }
    let ud_dir = outd.join("user_daily");
    let cd_dir = outd.join("campaign_daily");
    std::fs::create_dir_all(&ud_dir).unwrap();
    std::fs::create_dir_all(&cd_dir).unwrap();
    let any_rows = res.iter().any(|s| !s.ud.is_empty());
    let rev32 = std::env::var_os("SHOP_REV64").is_none() && res.iter().all(|s| s.ud.iter().all(|r| r.rev <= i32::MAX as u64));
    {
        let (names, cat_names, ud_dir, cd_dir, rows, camp_names, channels) = (&names, &cat_names, &ud_dir, &cd_dir, &rows, &camp_names, &channels);
        std::thread::scope(|sc| {
            sc.spawn(move || write_campaign_daily(&cd_dir.join("part-0.parquet"), rows, camp_names, channels));
            for (i, s) in res.iter().enumerate() {
                if !s.ud.is_empty() || (i == 0 && !any_rows) {
                    let ud = &s.ud;
                    sc.spawn(move || write_user_daily(&ud_dir.join(format!("part-{i}.parquet")), &[ud], cat_names, names, rev32));
                }
            }
        });
    }
    tick("written");
    std::process::exit(0);
}
