//! A small SMB2 client (Windows file sharing, Samba, NAS boxes): log in with NTLMv2 (or as a guest), list
//! folders and read files. Dialects 2.0.2 and 2.1, with HMAC-SHA256 signing, which every Windows since 7 and
//! Samba accept, also when they insist on signed traffic.
//!
//! shortcut: no SMB 3 encryption, so shares set to "require encryption" refuse us; add 3.x (AES-CMAC signing,
//! AES-CCM/GCM sealing) if someone has one. No share listing (it needs DCE/RPC over a pipe): the address names
//! the share, e.g. smb://nas/Music.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const NEGOTIATE: u16 = 0;
const SESSION_SETUP: u16 = 1;
const TREE_CONNECT: u16 = 3;
const CREATE: u16 = 5;
const CLOSE: u16 = 6;
const READ: u16 = 8;
const QUERY_DIRECTORY: u16 = 0x0E;

const STATUS_OK: u32 = 0;
const STATUS_MORE_PROCESSING: u32 = 0xC000_0016;
const STATUS_NO_MORE_FILES: u32 = 0x8000_0006;
const STATUS_END_OF_FILE: u32 = 0xC000_0011;
const STATUS_PENDING: u32 = 0x0000_0103;

const CHUNK: u32 = 64 * 1024;

pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
}

pub struct Smb {
    s: TcpStream,
    msg_id: u64,
    session: u64,
    tree: u32,
    sign_key: Option<[u8; 16]>,
    max_read: u32,
}

fn status_text(st: u32) -> String {
    match st {
        0xC000_006D => "the share refused the user name or password".into(),
        0xC000_0022 => "access denied".into(),
        0xC000_00CC => "no share by that name".into(),
        0xC000_0034 | 0xC000_003A => "no such file or folder".into(),
        0xC000_0072 | 0xC000_0071 => "that account is disabled or its password expired".into(),
        0xC000_00BB => "the share needs something this client doesn't do (SMB 3 encryption?)".into(),
        s => format!("SMB error {s:#010x}"),
    }
}

impl Smb {
    /// Connects to `host` (port 445 unless given as host:port) and logs in. An empty user logs in anonymously.
    pub fn connect(host: &str, user: &str, password: &str) -> Result<Smb, String> {
        let addr = if host.contains(':') { host.to_string() } else { format!("{host}:445") };
        let sa = addr.to_socket_addrs().map_err(|e| format!("{host}: {e}"))?.next().ok_or_else(|| format!("{host}: not found"))?;
        let s = TcpStream::connect_timeout(&sa, Duration::from_secs(8)).map_err(|e| format!("{host}: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(30))).ok();
        s.set_nodelay(true).ok();
        let mut c = Smb { s, msg_id: 0, session: 0, tree: 0, sign_key: None, max_read: CHUNK };
        c.negotiate()?;
        c.login(user, password)?;
        Ok(c)
    }

    fn header(&mut self, cmd: u16) -> Vec<u8> {
        let mut h = vec![0u8; 64];
        h[..4].copy_from_slice(b"\xFESMB");
        h[4..6].copy_from_slice(&64u16.to_le_bytes());
        h[6..8].copy_from_slice(&1u16.to_le_bytes()); // credit charge
        h[12..14].copy_from_slice(&cmd.to_le_bytes());
        h[14..16].copy_from_slice(&64u16.to_le_bytes()); // credits asked for
        h[24..32].copy_from_slice(&self.msg_id.to_le_bytes());
        h[36..40].copy_from_slice(&self.tree.to_le_bytes());
        h[40..48].copy_from_slice(&self.session.to_le_bytes());
        self.msg_id += 1;
        h
    }

    /// Sends a request and returns (status, the whole response, header first).
    fn call(&mut self, cmd: u16, body: &[u8]) -> Result<(u32, Vec<u8>), String> {
        let mut m = self.header(cmd);
        m.extend_from_slice(body);
        if let Some(k) = self.sign_key {
            m[16..20].copy_from_slice(&8u32.to_le_bytes()); // signed
            let sig = hmac_sha256(&k, &m);
            m[48..64].copy_from_slice(&sig[..16]);
        }
        let mut frame = (m.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(&m);
        self.s.write_all(&frame).map_err(|e| format!("SMB: {e}"))?;
        loop {
            let mut len = [0u8; 4];
            self.s.read_exact(&mut len).map_err(|e| format!("SMB: {e}"))?;
            let n = (u32::from_be_bytes(len) & 0xFF_FFFF) as usize;
            let mut r = vec![0u8; n];
            self.s.read_exact(&mut r).map_err(|e| format!("SMB: {e}"))?;
            if r.len() < 64 || &r[..4] != b"\xFESMB" {
                return Err("SMB: not an SMB2 server (too old: SMB 1 only?)".into());
            }
            let st = u32_at(&r, 8);
            // an interim answer; the real one follows
            if st == STATUS_PENDING && u32_at(&r, 16) & 2 != 0 {
                continue;
            }
            return Ok((st, r));
        }
    }

    fn negotiate(&mut self) -> Result<(), String> {
        let mut b = vec![0u8; 36];
        b[..2].copy_from_slice(&36u16.to_le_bytes());
        b[2..4].copy_from_slice(&2u16.to_le_bytes()); // dialect count
        b[4..6].copy_from_slice(&1u16.to_le_bytes()); // signing enabled
        b[12..28].copy_from_slice(&rand16());
        b.extend_from_slice(&0x0202u16.to_le_bytes());
        b.extend_from_slice(&0x0210u16.to_le_bytes());
        let (st, r) = self.call(NEGOTIATE, &b)?;
        if st != STATUS_OK {
            return Err(status_text(st));
        }
        let body = &r[64..];
        if body.len() < 40 {
            return Err("SMB: short negotiate answer".into());
        }
        self.max_read = u32_at(body, 32).clamp(4096, CHUNK);
        Ok(())
    }

    fn session_setup(&mut self, token: &[u8]) -> Result<(u32, Vec<u8>), String> {
        let mut b = vec![0u8; 24];
        b[..2].copy_from_slice(&25u16.to_le_bytes());
        b[3] = 1; // signing enabled
        b[12..14].copy_from_slice(&(64u16 + 24).to_le_bytes());
        b[14..16].copy_from_slice(&(token.len() as u16).to_le_bytes());
        b.extend_from_slice(token);
        let (st, r) = self.call(SESSION_SETUP, &b)?;
        self.session = u64_at(&r, 40);
        let body = &r[64..];
        let (off, len) = (u16_at(body, 4) as usize, u16_at(body, 6) as usize);
        Ok((st, r.get(off..off + len).unwrap_or(&[]).to_vec()))
    }

    fn login(&mut self, user: &str, password: &str) -> Result<(), String> {
        let (st, tok) = self.session_setup(&spnego_init(&ntlm_negotiate()))?;
        if st != STATUS_MORE_PROCESSING {
            return Err(status_text(st));
        }
        let at = tok.windows(8).position(|w| w == b"NTLMSSP\0").ok_or("SMB: no NTLM challenge")?;
        let chal = Challenge::parse(&tok[at..]).ok_or("SMB: bad NTLM challenge")?;
        let (domain, user) = user.split_once(['\\', '/']).unwrap_or(("", user));
        let (auth, key) = ntlm_authenticate(user, domain, password, &chal, rand16()[..8].try_into().unwrap());
        let (st, _) = self.session_setup(&spnego_resp(&auth))?;
        if st != STATUS_OK {
            return Err(status_text(st));
        }
        // guests and anonymous sessions can't sign
        if !user.is_empty() {
            self.sign_key = key;
        }
        Ok(())
    }

    /// Connects to a share (`\\host\share`).
    pub fn tree_connect(&mut self, host: &str, share: &str) -> Result<(), String> {
        let host = host.split(':').next().unwrap_or(host);
        let path = utf16(&format!("\\\\{host}\\{share}"));
        let mut b = vec![0u8; 8];
        b[..2].copy_from_slice(&9u16.to_le_bytes());
        b[4..6].copy_from_slice(&(64u16 + 8).to_le_bytes());
        b[6..8].copy_from_slice(&(path.len() as u16).to_le_bytes());
        b.extend_from_slice(&path);
        let (st, r) = self.call(TREE_CONNECT, &b)?;
        if st != STATUS_OK {
            return Err(status_text(st));
        }
        self.tree = u32_at(&r, 36);
        Ok(())
    }

    /// Opens a file or folder inside the share (`a/b/c`); its id and size.
    fn open(&mut self, path: &str, dir: bool) -> Result<([u8; 16], u64), String> {
        let name = utf16(&path.trim_matches('/').replace('/', "\\"));
        let mut b = vec![0u8; 56];
        b[..2].copy_from_slice(&57u16.to_le_bytes());
        b[4..8].copy_from_slice(&2u32.to_le_bytes()); // impersonation
        b[24..28].copy_from_slice(&0x0012_0089u32.to_le_bytes()); // read data/attributes/EA, synchronize
        b[32..36].copy_from_slice(&7u32.to_le_bytes()); // share read/write/delete
        b[36..40].copy_from_slice(&1u32.to_le_bytes()); // open existing
        b[40..44].copy_from_slice(&(if dir { 1u32 } else { 0x40 }).to_le_bytes());
        b[44..46].copy_from_slice(&(64u16 + 56).to_le_bytes());
        b[46..48].copy_from_slice(&(name.len() as u16).to_le_bytes());
        b.extend_from_slice(&name);
        if name.is_empty() {
            b.push(0);
        }
        let (st, r) = self.call(CREATE, &b)?;
        if st != STATUS_OK {
            return Err(status_text(st));
        }
        let body = &r[64..];
        let id = body.get(64..80).ok_or("SMB: short create answer")?;
        Ok((id.try_into().unwrap(), u64_at(body, 48)))
    }

    fn close(&mut self, id: &[u8; 16]) {
        let mut b = vec![0u8; 24];
        b[..2].copy_from_slice(&24u16.to_le_bytes());
        b[8..24].copy_from_slice(id);
        let _ = self.call(CLOSE, &b);
    }

    /// What's in a folder of the share ("" is its top).
    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let (id, _) = self.open(path, true)?;
        let res = self.list_open(&id);
        self.close(&id);
        res
    }

    fn list_open(&mut self, id: &[u8; 16]) -> Result<Vec<Entry>, String> {
        let star = utf16("*");
        let mut out = Vec::new();
        for first in std::iter::once(true).chain(std::iter::repeat(false)) {
            let mut b = vec![0u8; 32];
            b[..2].copy_from_slice(&33u16.to_le_bytes());
            b[2] = 1; // FileDirectoryInformation
            b[3] = if first { 1 } else { 0 }; // restart
            b[8..24].copy_from_slice(id);
            b[24..26].copy_from_slice(&(64u16 + 32).to_le_bytes());
            b[26..28].copy_from_slice(&(star.len() as u16).to_le_bytes());
            b[28..32].copy_from_slice(&CHUNK.to_le_bytes());
            b.extend_from_slice(&star);
            let (st, r) = self.call(QUERY_DIRECTORY, &b)?;
            if st == STATUS_NO_MORE_FILES {
                break;
            }
            if st != STATUS_OK {
                return Err(status_text(st));
            }
            let body = &r[64..];
            let (off, len) = (u16_at(body, 2) as usize, u32_at(body, 4) as usize);
            let buf = r.get(off..off + len).ok_or("SMB: short folder list")?;
            let mut p = 0;
            loop {
                let e = buf.get(p..).ok_or("SMB: bad folder list")?;
                if e.len() < 64 {
                    break;
                }
                let (next, attrs, nlen) = (u32_at(e, 0) as usize, u32_at(e, 56), u32_at(e, 60) as usize);
                let name = String::from_utf16_lossy(&e.get(64..64 + nlen).unwrap_or(&[]).as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect::<Vec<_>>());
                // not ".", "..", hidden or system files
                if name != "." && name != ".." && attrs & 0x6 == 0 {
                    out.push(Entry { name, dir: attrs & 0x10 != 0, size: u64_at(e, 40) });
                }
                if next == 0 {
                    break;
                }
                p += next;
            }
            if out.len() > 100_000 {
                break; // a server that never says it's done
            }
        }
        Ok(out)
    }

    /// Copies a file of the share into `out`; its size.
    pub fn read_file(&mut self, path: &str, out: &mut dyn Write) -> Result<u64, String> {
        let (id, size) = self.open(path, false)?;
        let res = self.read_open(&id, size, out);
        self.close(&id);
        res
    }

    fn read_open(&mut self, id: &[u8; 16], size: u64, out: &mut dyn Write) -> Result<u64, String> {
        let mut at = 0u64;
        while at < size {
            let want = (size - at).min(self.max_read as u64) as u32;
            let mut b = vec![0u8; 48];
            b[..2].copy_from_slice(&49u16.to_le_bytes());
            b[2] = 0x50;
            b[4..8].copy_from_slice(&want.to_le_bytes());
            b[8..16].copy_from_slice(&at.to_le_bytes());
            b[16..32].copy_from_slice(id);
            b.push(0);
            let (st, r) = self.call(READ, &b)?;
            if st == STATUS_END_OF_FILE {
                break;
            }
            if st != STATUS_OK {
                return Err(status_text(st));
            }
            let body = &r[64..];
            let (off, len) = (*body.get(2).ok_or("SMB: short read")? as usize, u32_at(body, 4) as usize);
            let data = r.get(off..off + len).ok_or("SMB: short read")?;
            if data.is_empty() {
                break;
            }
            out.write_all(data).map_err(|e| e.to_string())?;
            at += data.len() as u64;
        }
        if at < size {
            return Err(format!("only {at} of {size} bytes came")); // half a song isn't kept
        }
        Ok(at)
    }
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2).map_or(0, |x| u16::from_le_bytes([x[0], x[1]]))
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |x| u32::from_le_bytes(x.try_into().unwrap()))
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |x| u64::from_le_bytes(x.try_into().unwrap()))
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|w| w.to_le_bytes()).collect()
}

/// Not secret-grade, only unique: the client GUID and NTLM's client challenge.
fn rand16() -> [u8; 16] {
    use std::hash::{BuildHasher, Hasher};
    let mut out = [0u8; 16];
    for (i, half) in out.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() + i as u128);
        half.copy_from_slice(&h.finish().to_le_bytes());
    }
    out
}

// ---------------------------------------------------------------- NTLM (MS-NLMP)

const NTLM_FLAGS: u32 = 0x0000_0001 // unicode
    | 0x0000_0004 // request target
    | 0x0000_0010 // sign
    | 0x0000_0200 // NTLM
    | 0x0000_8000 // always sign
    | 0x0008_0000 // extended session security
    | 0x0080_0000 // target info
    | 0x2000_0000 // 128-bit
    | 0x8000_0000; // 56-bit

fn ntlm_negotiate() -> Vec<u8> {
    let mut m = b"NTLMSSP\0".to_vec();
    m.extend_from_slice(&1u32.to_le_bytes());
    m.extend_from_slice(&NTLM_FLAGS.to_le_bytes());
    m.extend_from_slice(&[0u8; 16]); // domain, workstation
    m
}

struct Challenge {
    server: [u8; 8],
    target_info: Vec<u8>,
}

impl Challenge {
    fn parse(m: &[u8]) -> Option<Challenge> {
        if u32_at(m, 8) != 2 {
            return None;
        }
        let (len, off) = (u16_at(m, 40) as usize, u32_at(m, 44) as usize);
        Some(Challenge { server: m.get(24..32)?.try_into().ok()?, target_info: m.get(off..off + len)?.to_vec() })
    }

    /// The server's time (MsvAvTimestamp), else ours, in Windows FILETIME.
    fn timestamp(&self) -> u64 {
        let mut p = 0;
        while p + 4 <= self.target_info.len() {
            let (id, len) = (u16_at(&self.target_info, p), u16_at(&self.target_info, p + 2) as usize);
            if id == 0 {
                break;
            }
            if id == 7 && len == 8 {
                return u64_at(&self.target_info, p + 4);
            }
            p += 4 + len;
        }
        let since_1601 = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64 / 100;
        since_1601 + 116_444_736_000_000_000
    }
}

/// The NTLMv2 response key (NTOWFv2).
fn ntowf_v2(user: &str, domain: &str, password: &str) -> [u8; 16] {
    let nt = md4(&utf16(password));
    hmac_md5(&nt, &utf16(&format!("{}{domain}", user.to_uppercase())))
}

/// The AUTHENTICATE message, and the session key to sign with (none for anonymous).
fn ntlm_authenticate(user: &str, domain: &str, password: &str, chal: &Challenge, client: [u8; 8]) -> (Vec<u8>, Option<[u8; 16]>) {
    let anonymous = user.is_empty() && password.is_empty();
    let (nt, lm, key) = if anonymous {
        (Vec::new(), Vec::new(), None)
    } else {
        let k = ntowf_v2(user, domain, password);
        let (proof, temp) = ntlmv2_proof(&k, &chal.server, &client, chal.timestamp(), &chal.target_info);
        let mut nt = proof.to_vec();
        nt.extend_from_slice(&temp);
        (nt, vec![0u8; 24], Some(hmac_md5(&k, &proof)))
    };
    let flags = if anonymous { NTLM_FLAGS | 0x800 } else { NTLM_FLAGS };
    let fields: [Vec<u8>; 6] = [lm, nt, utf16(domain), utf16(user), utf16("SNOWBEAT"), Vec::new()];
    let mut m = b"NTLMSSP\0".to_vec();
    m.extend_from_slice(&3u32.to_le_bytes());
    let mut off = 64u32;
    for f in &fields {
        m.extend_from_slice(&(f.len() as u16).to_le_bytes());
        m.extend_from_slice(&(f.len() as u16).to_le_bytes());
        m.extend_from_slice(&off.to_le_bytes());
        off += f.len() as u32;
    }
    m.extend_from_slice(&flags.to_le_bytes());
    for f in &fields {
        m.extend_from_slice(f);
    }
    (m, key)
}

/// NTProofStr and the client blob it covers (MS-NLMP 3.3.2).
fn ntlmv2_proof(key: &[u8; 16], server: &[u8; 8], client: &[u8; 8], time: u64, target_info: &[u8]) -> ([u8; 16], Vec<u8>) {
    let mut temp = vec![1u8, 1, 0, 0, 0, 0, 0, 0];
    temp.extend_from_slice(&time.to_le_bytes());
    temp.extend_from_slice(client);
    temp.extend_from_slice(&[0; 4]);
    temp.extend_from_slice(target_info);
    temp.extend_from_slice(&[0; 4]);
    let mut msg = server.to_vec();
    msg.extend_from_slice(&temp);
    (hmac_md5(key, &msg), temp)
}

// ---------------------------------------------------------------- SPNEGO wrapping (RFC 4178), DER by hand

fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![tag];
    match body.len() {
        n @ 0..=0x7F => v.push(n as u8),
        n @ 0x80..=0xFF => v.extend_from_slice(&[0x81, n as u8]),
        n => v.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]),
    }
    v.extend_from_slice(body);
    v
}

fn spnego_init(ntlm: &[u8]) -> Vec<u8> {
    const SPNEGO: &[u8] = &[0x06, 0x06, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x02];
    const NTLMSSP: &[u8] = &[0x06, 0x0A, 0x2B, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x02, 0x0A];
    let mech_types = der(0xA0, &der(0x30, NTLMSSP));
    let token = der(0xA2, &der(0x04, ntlm));
    let init = der(0xA0, &der(0x30, &[mech_types, token].concat()));
    der(0x60, &[SPNEGO, &init].concat())
}

fn spnego_resp(ntlm: &[u8]) -> Vec<u8> {
    der(0xA1, &der(0x30, &der(0xA2, &der(0x04, ntlm))))
}

// ---------------------------------------------------------------- hashes

fn hmac<const B: usize>(key: &[u8], msg: &[u8], hash: fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut k = [0u8; B];
    if key.len() > B {
        let h = hash(key);
        k[..h.len()].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let inner: Vec<u8> = k.iter().map(|b| b ^ 0x36).chain(msg.iter().copied()).collect();
    let outer: Vec<u8> = k.iter().map(|b| b ^ 0x5C).chain(hash(&inner)).collect();
    hash(&outer)
}

fn hmac_md5(key: &[u8], msg: &[u8]) -> [u8; 16] {
    use md5::Digest as _;
    hmac::<64>(key, msg, |d| md5::Md5::digest(d).to_vec()).try_into().unwrap()
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> Vec<u8> {
    use sha2::Digest as _;
    hmac::<64>(key, msg, |d| sha2::Sha256::digest(d).to_vec())
}

/// MD4 (RFC 1320), which NTLM's password hash still uses.
fn md4(input: &[u8]) -> [u8; 16] {
    let mut msg = input.to_vec();
    let bits = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_le_bytes());
    let mut h: [u32; 4] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476];
    for block in msg.chunks(64) {
        let x: Vec<u32> = block.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        let [mut a, mut b, mut c, mut d] = h;
        let f = |x: u32, y: u32, z: u32| (x & y) | (!x & z);
        let g = |x: u32, y: u32, z: u32| (x & y) | (x & z) | (y & z);
        let hh = |x: u32, y: u32, z: u32| x ^ y ^ z;
        for i in 0..16 {
            let s = [3, 7, 11, 19][i % 4];
            let t = a.wrapping_add(f(b, c, d)).wrapping_add(x[i]).rotate_left(s);
            (a, b, c, d) = (d, t, b, c);
        }
        for i in 0..16 {
            let s = [3, 5, 9, 13][i % 4];
            let k = (i % 4) * 4 + i / 4;
            let t = a.wrapping_add(g(b, c, d)).wrapping_add(x[k]).wrapping_add(0x5A82_7999).rotate_left(s);
            (a, b, c, d) = (d, t, b, c);
        }
        const ORDER: [usize; 16] = [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15];
        for (i, &k) in ORDER.iter().enumerate() {
            let s = [3, 9, 11, 15][i % 4];
            let t = a.wrapping_add(hh(b, c, d)).wrapping_add(x[k]).wrapping_add(0x6ED9_EBA1).rotate_left(s);
            (a, b, c, d) = (d, t, b, c);
        }
        h = [h[0].wrapping_add(a), h[1].wrapping_add(b), h[2].wrapping_add(c), h[3].wrapping_add(d)];
    }
    let mut out = [0u8; 16];
    for (o, v) in out.chunks_mut(4).zip(h) {
        o.copy_from_slice(&v.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn hashes_match_published_values() {
        assert_eq!(hex(&md4(b"")), "31d6cfe0d16ae931b73c59d7e0c089c0");
        assert_eq!(hex(&md4(b"abc")), "a448017aaf21d8525fc10ae87aa6729d");
        assert_eq!(hex(&md4(b"12345678901234567890123456789012345678901234567890123456789012345678901234567890")), "e33b4ddc9c38f2199c3e7b164fcc0536");
        assert_eq!(hex(&hmac_md5(b"Jefe", b"what do ya want for nothing?")), "750c783e6ab0b503eaa86e310a5db738");
        assert_eq!(hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    /// MS-NLMP 4.2.4: NTLMv2 with User / Domain / Password.
    #[test]
    fn ntlmv2_matches_the_spec_example() {
        assert_eq!(hex(&md4(&utf16("Password"))), "a4f49c406510bdcab6824ee7c30fd852");
        let k = ntowf_v2("User", "Domain", "Password");
        assert_eq!(hex(&k), "0c868a403bfd7a93a3001ef22ef02e3f");
        let ti = [0x02, 0x00, 0x0c, 0x00, 0x44, 0x00, 0x6f, 0x00, 0x6d, 0x00, 0x61, 0x00, 0x69, 0x00, 0x6e, 0x00, 0x01, 0x00, 0x0c, 0x00, 0x53, 0x00, 0x65, 0x00, 0x72, 0x00, 0x76, 0x00, 0x65, 0x00, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00];
        let (proof, _) = ntlmv2_proof(&k, &[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef], &[0xaa; 8], 0, &ti);
        assert_eq!(hex(&proof), "68cd0ab851e51c96aabc927bebef6a1c");
        assert_eq!(hex(&hmac_md5(&k, &proof)), "8de40ccadbc14a82f15cb0ad0de95ca3", "session base key");
    }

    #[test]
    fn der_lengths() {
        assert_eq!(der(0x04, &[1, 2]), vec![0x04, 2, 1, 2]);
        assert_eq!(&der(0x04, &[0; 200])[..3], &[0x04, 0x81, 200]);
        assert_eq!(&der(0x04, &[0; 300])[..4], &[0x04, 0x82, 1, 44]);
    }

    /// Against this machine's own SMB server, with a password that's wrong on purpose: getting "refused the
    /// user name or password" back means it understood every message up to the login.
    #[test]
    #[ignore]
    fn live_wrong_password_is_refused_cleanly() {
        let host = std::env::var("SMB_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        match Smb::connect(&host, "snowbeat-test", "not-the-password") {
            Err(e) => {
                println!("{e}");
                assert!(e.contains("refused the user name or password"), "{e}");
            }
            Ok(_) => panic!("logged in with a made-up account"),
        }
        // Windows 11 refuses anonymous logins by policy; it has to say so, not fail to parse ours
        match Smb::connect(&host, "", "") {
            Ok(mut c) => println!("anonymous IPC$: {:?}", c.tree_connect(&host, "IPC$")),
            Err(e) => assert!(e.contains("access denied") || e.contains("refused"), "{e}"),
        }
    }

    /// With a real account: SMB_HOST, SMB_USER (DOMAIN\\user or user), SMB_PASS, SMB_SHARE, SMB_PATH (a folder).
    #[test]
    #[ignore]
    fn live_list_and_read() {
        let v = |k: &str| std::env::var(k).unwrap_or_default();
        let host = v("SMB_HOST");
        let mut c = Smb::connect(&host, &v("SMB_USER"), &v("SMB_PASS")).unwrap();
        c.tree_connect(&host, &v("SMB_SHARE")).unwrap();
        let list = c.list(&v("SMB_PATH")).unwrap();
        for e in list.iter().take(10) {
            println!("{} {} {}", if e.dir { "dir " } else { "file" }, e.size, e.name);
        }
        if let Some(f) = list.iter().find(|e| !e.dir) {
            let mut buf = Vec::new();
            let n = c.read_file(&format!("{}/{}", v("SMB_PATH"), f.name), &mut buf).unwrap();
            assert_eq!((n, buf.len() as u64), (f.size, f.size));
            println!("read {} ({n} bytes)", f.name);
        }
    }
}
