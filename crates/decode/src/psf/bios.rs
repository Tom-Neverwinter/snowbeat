//! Our own stand-in for the PlayStation kernel (psx-spx "Kernel (BIOS)"): the A0/B0/C0 function vectors, the
//! exception handler with its four priority chains, events, root counter IRQs, the custom exit hook, the heap and
//! the string/memory helpers. Kernel state lives here in Rust; game code reaches it through stubs in low RAM.

use super::cpu::Psx;

/// Where the kernel's function tables sit (as on the real BIOS) and where their entries point. A jump into the
/// stub area traps into [`Psx::hle_entry`]; code that patches the "kernel" by writing there changes nothing.
const A0_TABLE: u32 = 0x200;
const B0_TABLE: u32 = 0x874;
const C0_TABLE: u32 = 0x674;
const A0_STUBS: u32 = 0x1000;
const B0_STUBS: u32 = 0x1400;
const C0_STUBS: u32 = 0x1600;
/// The default exit structure (SetDefaultExitFromException), and the stack exception handling runs on.
const DEFAULT_EXIT: u32 = 0x1800;
const KSTACK: u32 = 0x8000_FF00;
/// Guest calls made from the kernel return here.
pub const MAGIC: u32 = 0x8000_0010;
/// Instructions a kernel-made guest call may run before it is abandoned.
const CALL_BUDGET: u32 = 20_000_000;

#[derive(Clone, Copy, Default)]
struct Event {
    class: u32,
    spec: u32,
    mode: u32,
    func: u32,
    /// 0 free, 0x1000 disabled, 0x2000 enabled/busy, 0x4000 enabled/ready.
    status: u32,
}

#[derive(Clone, Copy, Default)]
struct Saved {
    r: [u32; 32],
    hi: u32,
    lo: u32,
    epc: u32,
    sr: u32,
}

#[derive(Clone, Default)]
pub struct Kernel {
    events: Vec<Event>,
    chains: [u32; 4],
    saved: Saved,
    custom_exit: u32,
    /// ChangeClearRCnt: acknowledge and return after delivering (timers 0..2, VBlank).
    auto_ack: [bool; 4],
    heap: (u32, u32),
    kheap: (u32, u32),
    seed: u32,
    /// Nesting of kernel-made guest calls; interrupts wait while it is non-zero.
    pub depth: u32,
    /// ReturnFromException ran inside a kernel-made call: unwind them all.
    abort: bool,
    warned: Vec<(u8, u32)>,
}

impl Psx {
    pub(super) fn install_stubs(&mut self) {
        for (table, stubs, n) in [(A0_TABLE, A0_STUBS, 0xC0), (B0_TABLE, B0_STUBS, 0x60), (C0_TABLE, C0_STUBS, 0x20)] {
            for i in 0..n {
                self.poke(table + i * 4, 0x8000_0000 | (stubs + i * 4));
            }
        }
        self.poke(DEFAULT_EXIT, 0x8000_0000 | (B0_STUBS + 0x17 * 4));
        self.poke(DEFAULT_EXIT + 4, KSTACK - 4);
        self.k.auto_ack = [true; 4];
        self.k.kheap = (0x8000_A000, 0x8000_E000);
        self.k.seed = 0x24040001;
    }

    fn poke(&mut self, a: u32, v: u32) {
        let i = (a & 0x1F_FFFC) as usize;
        self.ram[i..i + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// Handles a jump into the kernel's low memory; false when the address isn't one of ours.
    pub(super) fn hle_entry(&mut self) -> bool {
        let p = self.pc & 0x1FFF_FFFF;
        let (vec, n) = match p {
            0x80 => (0x80, 0),
            0xA0 => (0xA0, self.r[9] & 0xFF),
            0xB0 => (0xB0, self.r[9] & 0xFF),
            0xC0 => (0xC0, self.r[9] & 0xFF),
            0 | 0x10 => (0, 0),
            _ if (A0_STUBS..A0_STUBS + 0xC0 * 4).contains(&p) => (0xA0, (p - A0_STUBS) / 4),
            _ if (B0_STUBS..B0_STUBS + 0x60 * 4).contains(&p) => (0xB0, (p - B0_STUBS) / 4),
            _ if (C0_STUBS..C0_STUBS + 0x20 * 4).contains(&p) => (0xC0, (p - C0_STUBS) / 4),
            _ => return false,
        };
        self.flush_load();
        self.cycles += 40;
        match (vec, n) {
            (0x80, _) | (0xC0, 6) => self.exception_entry(),
            (0, _) => {
                // a call through a null pointer (or a stray return): just return
                let ra = self.r[31];
                self.set_pc(ra);
            }
            (0xA0, n) => {
                let v = self.bios_a0(n);
                self.ret(v);
            }
            (0xB0, n) => {
                if let Some(v) = self.bios_b0(n) {
                    self.ret(v);
                }
            }
            (_, n) => {
                let v = self.bios_c0(n);
                self.ret(v);
            }
        }
        true
    }

    fn ret(&mut self, v: u32) {
        self.r[2] = v;
        let ra = self.r[31];
        self.set_pc(ra);
    }

    fn warn(&mut self, vec: u8, n: u32) {
        if !self.k.warned.contains(&(vec, n)) {
            self.k.warned.push((vec, n));
            crate::log(&format!("psf: kernel call {vec:02X}:{n:02X} not emulated"));
        }
    }

    /// Calls guest code from the kernel and runs it until it returns.
    pub(super) fn call_guest(&mut self, func: u32, args: &[u32]) -> u32 {
        // an event handler that raises its own event would go on until the stack overflows
        if func == 0 || self.k.abort || self.k.depth > 8 {
            return 0;
        }
        let (pc, next, ra) = (self.pc, self.next_pc, self.r[31]);
        for (i, a) in args.iter().enumerate() {
            self.r[4 + i] = *a;
        }
        self.r[31] = MAGIC;
        self.set_pc(func);
        self.k.depth += 1;
        let mut budget = CALL_BUDGET;
        while self.pc != MAGIC && !self.k.abort && budget > 0 {
            self.step();
            budget -= 1;
        }
        self.flush_load();
        if budget == 0 {
            crate::log(&format!("psf: guest call to {func:08X} never returned"));
        }
        self.k.depth -= 1;
        let v = self.r[2];
        self.r[31] = ra;
        self.pc = pc;
        self.next_pc = next;
        v
    }

    // ------------------------------------------------------------------ exceptions

    fn exception_entry(&mut self) {
        let code = (self.cause >> 2) & 0x1F;
        if code == 8 {
            match self.r[4] {
                1 => {
                    self.r[2] = (self.sr & 0x404 == 0x404) as u32;
                    self.sr &= !0x404;
                }
                2 => self.sr |= 0x404,
                _ => {}
            }
            let epc = self.epc.wrapping_add(4);
            self.rfe(epc);
            return;
        }
        if code != 0 {
            self.warn(0x80, code);
            let epc = self.epc.wrapping_add(4);
            self.rfe(epc);
            return;
        }
        self.k.saved = Saved { r: self.r, hi: self.hi, lo: self.lo, epc: self.epc, sr: self.sr };
        self.r[29] = KSTACK;
        self.k.abort = false;
        'chains: for prio in 0..4 {
            let mut e = self.k.chains[prio];
            let mut guard = 0;
            while e != 0 && guard < 64 {
                let (next, f2, f1) = (self.read32(e), self.read32(e + 4), self.read32(e + 8));
                let v = self.call_guest(f1, &[]);
                if v != 0 && f2 != 0 {
                    self.call_guest(f2, &[v]);
                }
                if self.k.abort {
                    break 'chains;
                }
                e = next;
                guard += 1;
            }
            if prio == 1 && self.root_counter_irqs() {
                break;
            }
        }
        if std::mem::take(&mut self.k.abort) {
            self.return_from_exception();
            return;
        }
        let x = self.k.custom_exit;
        if x != 0 && x != DEFAULT_EXIT {
            let ra = self.read32(x);
            self.r[29] = self.read32(x + 4);
            self.r[30] = self.read32(x + 8);
            for i in 0..8 {
                self.r[16 + i] = self.read32(x + 12 + i as u32 * 4);
            }
            self.r[28] = self.read32(x + 0x2C);
            self.r[2] = 1;
            self.set_pc(ra);
        } else {
            self.return_from_exception();
        }
    }

    /// The kernel's own VBlank and timer handlers (priority 1): deliver the root counter events.
    /// Returns true when one acknowledged its IRQ and returned from the exception.
    fn root_counter_irqs(&mut self) -> bool {
        for (n, bit) in [(3usize, 0u32), (2, 6), (1, 5), (0, 4)] {
            if self.istat & self.imask & (1 << bit) != 0 {
                self.deliver(0xF200_0000 + n as u32, 2);
                if self.k.auto_ack[n] {
                    self.istat &= !(1 << bit);
                    return true;
                }
            }
        }
        false
    }

    fn rfe(&mut self, pc: u32) {
        self.sr = (self.sr & !0xF) | ((self.sr >> 2) & 0xF);
        self.set_pc(pc);
    }

    fn return_from_exception(&mut self) {
        let s = self.k.saved;
        let k0 = self.r[26];
        self.r = s.r;
        self.r[26] = k0;
        self.hi = s.hi;
        self.lo = s.lo;
        self.sr = s.sr;
        self.rfe(s.epc);
    }

    // ------------------------------------------------------------------ events

    fn deliver(&mut self, class: u32, spec: u32) {
        for i in 0..self.k.events.len() {
            let e = self.k.events[i];
            if e.class != class || e.spec != spec || e.status != 0x2000 {
                continue;
            }
            if e.mode == 0x2000 {
                self.k.events[i].status = 0x4000;
            } else if e.mode == 0x1000 && e.func != 0 {
                self.call_guest(e.func, &[]);
            }
        }
    }

    fn event(&mut self, id: u32) -> Option<&mut Event> {
        let i = id.wrapping_sub(0xF100_0000) as usize;
        self.k.events.get_mut(i).filter(|e| e.status != 0)
    }

    // ------------------------------------------------------------------ A0

    fn bios_a0(&mut self, n: u32) -> u32 {
        let [a0, a1, a2] = [self.r[4], self.r[5], self.r[6]];
        match n {
            0x0E | 0x0F => (a0 as i32).unsigned_abs(),
            0x13 => {
                // SaveState(buf)
                let regs = [self.r[31], self.r[29], self.r[30]];
                for (i, v) in regs.iter().enumerate() {
                    self.write32(a0 + i as u32 * 4, *v);
                }
                for i in 0..8 {
                    self.write32(a0 + 12 + i * 4, self.r[16 + i as usize]);
                }
                self.write32(a0 + 0x2C, self.r[28]);
                0
            }
            0x14 => {
                // RestoreState(buf, param): returns from SaveState again
                self.r[31] = self.read32(a0);
                self.r[29] = self.read32(a0 + 4);
                self.r[30] = self.read32(a0 + 8);
                for i in 0..8 {
                    self.r[16 + i as usize] = self.read32(a0 + 12 + i * 4);
                }
                self.r[28] = self.read32(a0 + 0x2C);
                a1
            }
            0x15 => {
                let end = a0 + self.strlen(a0);
                let len = self.strlen(a1) + 1;
                self.copy(end, a1, len);
                a0
            }
            0x17 | 0x18 => {
                let max = if n == 0x18 { a2 } else { u32::MAX };
                let mut i = 0;
                while i < max {
                    let (x, y) = (self.read8(a0 + i), self.read8(a1 + i));
                    if x != y {
                        return (x as i32 - y as i32) as u32;
                    }
                    if x == 0 {
                        break;
                    }
                    i += 1;
                }
                0
            }
            0x19 => {
                let len = self.strlen(a1) + 1;
                self.copy(a0, a1, len);
                a0
            }
            0x1A => {
                let len = (self.strlen(a1) + 1).min(a2);
                self.copy(a0, a1, len);
                for i in len..a2 {
                    self.write8(a0 + i, 0);
                }
                a0
            }
            0x1B => self.strlen(a0),
            0x1C | 0x1E => {
                let mut p = a0;
                loop {
                    let c = self.read8(p);
                    if c == a1 as u8 {
                        break p;
                    }
                    if c == 0 {
                        break 0;
                    }
                    p += 1;
                }
            }
            0x25 => (a0 as u8).to_ascii_uppercase() as u32,
            0x26 => (a0 as u8).to_ascii_lowercase() as u32,
            0x27 => {
                self.copy(a1, a0, a2);
                0
            }
            0x28 => {
                for i in 0..a1 {
                    self.write8(a0 + i, 0);
                }
                0
            }
            0x2A | 0x2C => {
                self.copy(a0, a1, a2);
                a0
            }
            0x2B => {
                for i in 0..a2 {
                    self.write8(a0 + i, a1 as u8);
                }
                a0
            }
            0x29 | 0x2D => {
                for i in 0..a2 {
                    let (x, y) = (self.read8(a0 + i), self.read8(a1 + i));
                    if x != y {
                        return (x as i32 - y as i32) as u32;
                    }
                }
                0
            }
            0x2F => {
                self.k.seed = self.k.seed.wrapping_mul(0x41C6_4E6D).wrapping_add(0x3039);
                (self.k.seed >> 16) & 0x7FFF
            }
            0x30 => {
                self.k.seed = a0;
                0
            }
            0x33 => self.malloc(a0, false),
            0x34 => 0,
            0x37 => {
                let size = a0.wrapping_mul(a1);
                let p = self.malloc(size, false);
                for i in 0..size {
                    self.write8(p + i, 0);
                }
                p
            }
            0x38 => {
                let p = self.malloc(a1, false);
                if a0 != 0 && p != 0 {
                    let old = self.read32(a0.wrapping_sub(4));
                    self.copy(p, a0, old.min(a1));
                }
                p
            }
            0x39 => {
                self.k.heap = (a0, a0.wrapping_add(a1));
                0
            }
            // printf/puts/putchar, FlushCache, SetConf/GetConf/SetMemSize and other no-ops
            0x3B..=0x3F | 0x44 | 0x9C | 0x9D | 0x9F | 0x45 | 0x48 => 0,
            0x57..=0x5A | 0x73..=0x77 | 0xB0 | 0xB1 | 0xB3 => 0,
            _ => {
                self.warn(0xA0, n);
                0
            }
        }
    }

    fn strlen(&mut self, a: u32) -> u32 {
        let mut n = 0;
        while n < 0x10_0000 && self.read8(a + n) != 0 {
            n += 1;
        }
        n
    }

    /// memmove semantics (overlap-safe).
    fn copy(&mut self, dst: u32, src: u32, len: u32) {
        let bytes: Vec<u8> = (0..len.min(0x20_0000)).map(|i| self.read8(src.wrapping_add(i))).collect();
        for (i, b) in bytes.into_iter().enumerate() {
            self.write8(dst.wrapping_add(i as u32), b);
        }
    }

    /// shortcut: a bump allocator that never frees; drivers allocate once at start-up. A real free list if a
    /// rip runs out of heap.
    fn malloc(&mut self, size: u32, kernel: bool) -> u32 {
        let heap = if kernel { &mut self.k.kheap } else { &mut self.k.heap };
        let block = (heap.0 + 3) & !3;
        let end = block.wrapping_add(4).wrapping_add((size + 3) & !3);
        if heap.0 == 0 || end > heap.1 {
            return 0;
        }
        heap.0 = end;
        self.write32(block, size);
        block + 4
    }

    // ------------------------------------------------------------------ B0

    /// None when the call doesn't return yet (WaitEvent, ReturnFromException).
    fn bios_b0(&mut self, n: u32) -> Option<u32> {
        let [a0, a1, a2, a3] = [self.r[4], self.r[5], self.r[6], self.r[7]];
        let timer = |t: u32| 0x1F80_1100 + t * 0x10;
        Some(match n {
            0x00 => self.malloc(a0, true),
            0x01 => 0,
            0x02 => {
                // init_timer(t, reload, flags)
                if a0 < 3 {
                    let mut mode = 0;
                    if a2 & 0x1000 != 0 {
                        mode |= 0x50;
                    }
                    if a2 & 0x0100 != 0 {
                        mode |= 0x08;
                    }
                    if a2 & 0x0010 != 0 {
                        mode |= 0x01;
                    }
                    if a2 & 0x0001 != 0 {
                        mode |= if a0 == 2 { 0x200 } else { 0x100 };
                    }
                    self.write32(timer(a0) + 8, a1);
                    self.write32(timer(a0) + 4, mode);
                }
                1
            }
            0x03 => {
                if a0 < 3 {
                    self.read32(timer(a0)) & 0xFFFF
                } else {
                    0
                }
            }
            0x04 | 0x05 => {
                let bit = if a0 < 3 { 1 << (4 + a0) } else { 1 };
                if n == 4 {
                    self.imask |= bit;
                } else {
                    self.imask &= !bit;
                }
                1
            }
            0x06 => {
                if a0 < 3 {
                    self.write32(timer(a0), 0);
                    1
                } else {
                    0
                }
            }
            0x07 => {
                self.deliver(a0, a1);
                0
            }
            0x08 => {
                let ev = Event { class: a0, spec: a1, mode: a2, func: a3, status: 0x1000 };
                let i = match self.k.events.iter().position(|e| e.status == 0) {
                    Some(i) => {
                        self.k.events[i] = ev;
                        i
                    }
                    None => {
                        self.k.events.push(ev);
                        self.k.events.len() - 1
                    }
                };
                0xF100_0000 + i as u32
            }
            0x09 => {
                if let Some(e) = self.event(a0) {
                    e.status = 0;
                }
                1
            }
            0x0A => {
                let depth = self.k.depth;
                match self.event(a0) {
                    Some(e) if e.status == 0x4000 => {
                        e.status = 0x2000;
                        1
                    }
                    Some(e) if e.status == 0x2000 && e.mode == 0x2000 && depth == 0 => {
                        // not ready: sleep here until an interrupt, then ask again
                        self.halted = true;
                        return None;
                    }
                    _ => 0,
                }
            }
            0x0B => match self.event(a0) {
                Some(e) if e.status == 0x4000 => {
                    e.status = 0x2000;
                    1
                }
                _ => 0,
            },
            0x0C | 0x0D => {
                if let Some(e) = self.event(a0) {
                    e.status = if n == 0x0C { 0x2000 } else { 0x1000 };
                }
                1
            }
            0x20 => {
                for e in &mut self.k.events {
                    if e.class == a0 && e.spec == a1 && e.status == 0x4000 && e.mode == 0x2000 {
                        e.status = 0x2000;
                    }
                }
                0
            }
            // pads, threads (only the main one exists), TTY
            0x0E => 0xFF00_0001,
            0x0F | 0x10 | 0x12..=0x16 | 0x3C..=0x3F | 0x5B => 1,
            0x17 => {
                if self.k.depth > 0 {
                    self.k.abort = true;
                } else {
                    self.return_from_exception();
                }
                return None;
            }
            0x18 => {
                self.k.custom_exit = 0;
                DEFAULT_EXIT
            }
            0x19 => {
                self.k.custom_exit = a0;
                0
            }
            0x56 => C0_TABLE,
            0x57 => B0_TABLE,
            _ => {
                self.warn(0xB0, n);
                0
            }
        })
    }

    // ------------------------------------------------------------------ C0

    fn bios_c0(&mut self, n: u32) -> u32 {
        let [a0, a1] = [self.r[4], self.r[5]];
        match n {
            0x02 => {
                // SysEnqIntRP(prio, struc): in at the front
                let p = (a0 & 3) as usize;
                self.write32(a1, self.k.chains[p]);
                self.k.chains[p] = a1;
                0
            }
            0x03 => {
                let p = (a0 & 3) as usize;
                let mut prev = 0;
                let mut e = self.k.chains[p];
                let mut guard = 0; // a struct put in twice links to itself
                while e != 0 && guard < 64 {
                    guard += 1;
                    let next = self.read32(e);
                    if e == a1 {
                        if prev == 0 {
                            self.k.chains[p] = next;
                        } else {
                            self.write32(prev, next);
                        }
                        return a1;
                    }
                    prev = e;
                    e = next;
                }
                0
            }
            0x0A => {
                let t = (a0 & 3) as usize;
                let old = self.k.auto_ack[t] as u32;
                self.k.auto_ack[t] = a1 != 0;
                old
            }
            0x00 | 0x01 | 0x07 | 0x08 | 0x0C | 0x0D | 0x12 | 0x1C => 0,
            _ => {
                self.warn(0xC0, n);
                0
            }
        }
    }
}
