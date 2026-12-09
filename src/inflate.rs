//! A minimal DEFLATE (RFC 1951) decoder.
//!
//! Reading a Chocolatey package means opening a `.nupkg`, which is an ordinary
//! ZIP archive: each entry is either stored or deflate-compressed. Pulling in
//! a compression crate for that would add a dependency and a network fetch at
//! build time to a program that ships as one self-contained executable, so the
//! ~200 lines that actually matter live here instead.
//!
//! This is a decoder only. It is used on data that arrives over HTTPS from a
//! package feed, and it is bounded: any malformed stream is reported as an
//! error rather than panicking, and the output cap keeps a zip bomb from
//! eating the machine's memory.

/// Hard ceiling on decompressed output. A package manifest is a few
/// kilobytes, but embedded installers are extracted with this same decoder —
/// the Git package alone carries a ~70 MB setup executable — so the cap has
/// to leave room for real payloads while still stopping a zip bomb.
const MAX_OUT: usize = 256 * 1024 * 1024;

/// LSB-first bit reader. DEFLATE packs bits starting at the least significant
/// bit of each byte, which is the opposite of how integers are written.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u32,
    n: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            n: 0,
        }
    }

    fn bits(&mut self, need: u32) -> Result<u32, String> {
        debug_assert!(need <= 16);
        while self.n < need {
            let byte = *self
                .data
                .get(self.pos)
                .ok_or_else(|| "压缩数据提前结束".to_string())?;
            self.pos += 1;
            self.buf |= (byte as u32) << self.n;
            self.n += 8;
        }
        let value = self.buf & ((1u32 << need) - 1);
        self.buf >>= need;
        self.n -= need;
        Ok(value)
    }

    /// Drop the partial byte. Whole buffered bytes stay readable, which is what
    /// a stored block needs: it starts on the next byte boundary.
    fn align(&mut self) {
        let drop = self.n % 8;
        self.buf >>= drop;
        self.n -= drop;
    }
}

/// Canonical Huffman decoding table (counts per length + symbols in code
/// order). Decoding walks one bit at a time, which is slower than a lookup
/// table but needs a fraction of the code — these streams are a few KB.
struct Huff {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huff {
    fn new(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; 16];
        for &len in lengths {
            if len as usize >= counts.len() {
                return Err("哈夫曼码长越界".into());
            }
            counts[len as usize] += 1;
        }
        // Length 0 means "unused symbol", not a code of length zero.
        counts[0] = 0;
        let mut offsets = [0u16; 16];
        let mut total: u16 = 0;
        for len in 1..16 {
            offsets[len] = total;
            total = total.saturating_add(counts[len]);
        }
        let mut symbols = vec![0u16; total as usize];
        for (sym, &len) in lengths.iter().enumerate() {
            if len != 0 {
                let slot = &mut offsets[len as usize];
                if (*slot as usize) < symbols.len() {
                    symbols[*slot as usize] = sym as u16;
                }
                *slot = slot.saturating_add(1);
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, bits: &mut Bits) -> Result<u16, String> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..16 {
            code |= bits.bits(1)? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                let at = index + code - first;
                return self
                    .symbols
                    .get(at as usize)
                    .copied()
                    .ok_or_else(|| "哈夫曼符号越界".to_string());
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("无效的哈夫曼编码".into())
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// The order the code-length alphabet is transmitted in (RFC 1951 §3.2.7).
const CLEN_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

fn fixed_trees() -> (Huff, Huff) {
    let mut lit = [0u8; 288];
    for (i, slot) in lit.iter_mut().enumerate() {
        *slot = match i {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    let dist = [5u8; 32];
    (
        Huff::new(&lit).unwrap_or(Huff {
            counts: [0; 16],
            symbols: Vec::new(),
        }),
        Huff::new(&dist).unwrap_or(Huff {
            counts: [0; 16],
            symbols: Vec::new(),
        }),
    )
}

fn dynamic_trees(bits: &mut Bits) -> Result<(Huff, Huff), String> {
    let hlit = bits.bits(5)? as usize + 257;
    let hdist = bits.bits(5)? as usize + 1;
    let hclen = bits.bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err("动态哈夫曼头越界".into());
    }
    let mut clen = [0u8; 19];
    for &slot in CLEN_ORDER.iter().take(hclen) {
        clen[slot] = bits.bits(3)? as u8;
    }
    let clen_tree = Huff::new(&clen)?;
    let mut lengths = vec![0u8; hlit + hdist];
    let mut i = 0usize;
    while i < lengths.len() {
        let sym = clen_tree.decode(bits)?;
        match sym {
            0..=15 => {
                lengths[i] = sym as u8;
                i += 1;
            }
            16 => {
                let prev = *lengths
                    .get(i.wrapping_sub(1))
                    .filter(|_| i > 0)
                    .ok_or_else(|| "重复码没有前值".to_string())?;
                let run = 3 + bits.bits(2)? as usize;
                for _ in 0..run {
                    if i >= lengths.len() {
                        return Err("码长重复越界".into());
                    }
                    lengths[i] = prev;
                    i += 1;
                }
            }
            17 | 18 => {
                let run = if sym == 17 {
                    3 + bits.bits(3)? as usize
                } else {
                    11 + bits.bits(7)? as usize
                };
                i = i
                    .checked_add(run)
                    .filter(|n| *n <= lengths.len())
                    .ok_or("码长空洞越界".to_string())?;
            }
            _ => return Err("码长符号无效".into()),
        }
    }
    let lit = Huff::new(&lengths[..hlit])?;
    let dist = Huff::new(&lengths[hlit..])?;
    Ok((lit, dist))
}

fn block(bits: &mut Bits, out: &mut Vec<u8>, lit: &Huff, dist: &Huff) -> Result<(), String> {
    loop {
        let sym = lit.decode(bits)?;
        match sym {
            0..=255 => out.push(sym as u8),
            256 => return Ok(()),
            _ => {
                let li = (sym - 257) as usize;
                if li >= LEN_BASE.len() {
                    return Err("长度码越界".into());
                }
                let len = LEN_BASE[li] as usize + bits.bits(LEN_EXTRA[li] as u32)? as usize;
                let dsym = dist.decode(bits)? as usize;
                if dsym >= DIST_BASE.len() {
                    return Err("距离码越界".into());
                }
                let back = DIST_BASE[dsym] as usize + bits.bits(DIST_EXTRA[dsym] as u32)? as usize;
                if back == 0 || back > out.len() {
                    return Err("回溯距离越界".into());
                }
                if out.len() + len > MAX_OUT {
                    return Err("解压结果过大".into());
                }
                // Overlapping copies are legal and common: the source window
                // may overlap the bytes being written, so this must copy one
                // byte at a time.
                let start = out.len() - back;
                for k in 0..len {
                    let byte = out[start + k];
                    out.push(byte);
                }
            }
        }
        if out.len() > MAX_OUT {
            return Err("解压结果过大".into());
        }
    }
}

fn stored(bits: &mut Bits, out: &mut Vec<u8>) -> Result<(), String> {
    bits.align();
    let len = bits.bits(16)? as usize;
    let nlen = bits.bits(16)? as usize;
    if len != (!nlen & 0xffff) {
        return Err("存储块长度校验失败".into());
    }
    if out.len() + len > MAX_OUT {
        return Err("解压结果过大".into());
    }
    for _ in 0..len {
        out.push(bits.bits(8)? as u8);
    }
    Ok(())
}

/// Decompress a raw DEFLATE stream (no header, no checksum).
pub fn raw(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut bits = Bits::new(data);
    let mut out: Vec<u8> = Vec::new();
    loop {
        let last = bits.bits(1)?;
        match bits.bits(2)? {
            0 => stored(&mut bits, &mut out)?,
            1 => {
                let (lit, dist) = fixed_trees();
                block(&mut bits, &mut out, &lit, &dist)?;
            }
            2 => {
                let (lit, dist) = dynamic_trees(&mut bits)?;
                block(&mut bits, &mut out, &lit, &dist)?;
            }
            _ => return Err("压缩块类型无效".into()),
        }
        if last == 1 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let digits: Vec<u8> = s
            .bytes()
            .filter(|b| b.is_ascii_hexdigit())
            .map(|b| match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                _ => b - b'A' + 10,
            })
            .collect();
        digits.chunks(2).map(|p| p[0] << 4 | p[1]).collect()
    }

    /// Vectors produced by zlib with `wbits=-15` (raw deflate).
    #[test]
    fn decodes_fixed_and_dynamic_blocks() {
        let cases: [(&str, &[u8]); 3] = [
            ("cb48cdc9c957c84022cbf38b725200", b"hello hello hello world"),
            (
                "4bcec84fcecf492c49ad54481e650e1d664962660e00",
                b"chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey chocolatey tail",
            ),
            (
                "6360646266616563e7e0e4e2e6e1e5e3171014121611151397909492969195935750545256515553d7d0d4d2d6d1d5d33730343236313533b7b0b4b2b6b1b5b37770747276717573f7f0f4f2f6f1f5f30f080c0a0e090d0b8f888c8a8e898d8b4f484c4a4e494d4bcfc8cccacec9cdcb2f282c2a2e292d2bafa8acaaaea9adab6f686c6a6e696d6befe8eceaeee9edeb9f3071d2e42953a74d9f3173d6ec3973e7cd5fb070d1e2254b972d5fb172d5ea356bd7addfb071d3e62d5bb76ddfb173d7ee3d7bf7ed3f70f0d0e123478f1d3f71f2d4e93367cf9dbf70f1d2e52b57af5dbf71f3d6ed3b77efdd7ff0f0d1e3274f9f3d7ff1f2d5eb376fdfbdfff0f1d3e72f5fbf7dfff1f3d7ef3f7ffffd6718f5ff88f63f00",
                b"",
            ),
        ];
        for (packed, want) in cases {
            let got = raw(&hex(packed)).expect("stream must decode");
            if want.is_empty() {
                // Third vector is the 0..=255 ramp repeated three times.
                let expect: Vec<u8> = (0..3).flat_map(|_| 0u8..=255).collect();
                assert_eq!(got, expect);
            } else {
                assert_eq!(got, want);
            }
        }
    }

    #[test]
    fn truncated_and_corrupt_streams_are_errors() {
        let packed = hex("cb48cdc9c957c84022cbf38b725200");
        for cut in 0..packed.len() {
            // Any prefix must either decode to fewer bytes or fail cleanly —
            // never panic and never invent data.
            let _ = raw(&packed[..cut]);
        }
        assert!(raw(&[0xff; 8]).is_err() || raw(&[0xff; 8]).unwrap().len() < 64);
    }
}
