//! Minimal ZIP reader — enough for `.nupkg` and GitHub source archives.
//!
//! Both are ordinary ZIPs, and entries are either stored or a *bare* DEFLATE
//! stream (no zlib header), which is why this reads the central directory by
//! hand instead of pulling in a crate: the whole thing is 100 lines and keeps
//! the release binary at one file.

pub struct ZipEntry {
    pub name: String,
    method: u16,
    compressed: u32,
    /// Offset of the entry's local file header.
    header: u32,
}

pub struct Zip<'a> {
    data: &'a [u8],
    pub entries: Vec<ZipEntry>,
}

impl<'a> Zip<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self, String> {
        let eocd = find_eocd(data).ok_or_else(|| "不是有效的 zip 包".to_string())?;
        let count = u16::from_le_bytes([data[eocd + 10], data[eocd + 11]]) as usize;
        let cd = u32::from_le_bytes([
            data[eocd + 16],
            data[eocd + 17],
            data[eocd + 18],
            data[eocd + 19],
        ]) as usize;
        let mut entries = Vec::new();
        let mut p = cd;
        for _ in 0..count {
            if p + 46 > data.len() || &data[p..p + 4] != b"PK\x01\x02" {
                break;
            }
            let method = u16::from_le_bytes([data[p + 10], data[p + 11]]);
            let compressed =
                u32::from_le_bytes([data[p + 20], data[p + 21], data[p + 22], data[p + 23]]);
            let name_len = u16::from_le_bytes([data[p + 28], data[p + 29]]) as usize;
            let extra_len = u16::from_le_bytes([data[p + 30], data[p + 31]]) as usize;
            let comment_len = u16::from_le_bytes([data[p + 32], data[p + 33]]) as usize;
            let header =
                u32::from_le_bytes([data[p + 42], data[p + 43], data[p + 44], data[p + 45]]);
            if p + 46 + name_len > data.len() {
                break;
            }
            let name = String::from_utf8_lossy(&data[p + 46..p + 46 + name_len]).to_string();
            entries.push(ZipEntry {
                name,
                method,
                compressed,
                header,
            });
            p += 46 + name_len + extra_len + comment_len;
        }
        if entries.is_empty() {
            return Err("包体是空的".into());
        }
        Ok(Self { data, entries })
    }

    pub fn read(&self, entry: &ZipEntry) -> Result<Vec<u8>, String> {
        let head = entry.header as usize;
        if head + 30 > self.data.len() || &self.data[head..head + 4] != b"PK\x03\x04" {
            return Err(format!("{} 的数据块损坏", entry.name));
        }
        if entry.compressed == u32::MAX {
            return Err(format!("{} 使用了 zip64，暂不支持", entry.name));
        }
        let name_len = u16::from_le_bytes([self.data[head + 26], self.data[head + 27]]) as usize;
        let extra_len = u16::from_le_bytes([self.data[head + 28], self.data[head + 29]]) as usize;
        let start = head + 30 + name_len + extra_len;
        let end = start + entry.compressed as usize;
        if end > self.data.len() {
            return Err(format!("{} 的数据超出包体", entry.name));
        }
        let raw = &self.data[start..end];
        match entry.method {
            0 => Ok(raw.to_vec()),
            // ZIP stores a bare DEFLATE stream, with no zlib header.
            8 => crate::inflate::raw(raw),
            m => Err(format!("{} 使用了不支持的压缩方式 {}", entry.name, m)),
        }
    }

    pub fn read_text(&self, entry: &ZipEntry) -> Result<String, String> {
        let bytes = self.read(entry)?;
        Ok(String::from_utf8_lossy(&bytes).replace("\r\n", "\n"))
    }
}

fn find_eocd(data: &[u8]) -> Option<usize> {
    if data.len() < 22 {
        return None;
    }
    let floor = data.len().saturating_sub(22 + 65535);
    let mut i = data.len() - 22;
    loop {
        if &data[i..i + 4] == b"PK\x05\x06" {
            return Some(i);
        }
        if i == floor {
            return None;
        }
        i -= 1;
    }
}

/// A stored-only ZIP built in the test, so the reader is exercised without
/// network or fixtures.
#[cfg(test)]
pub(crate) fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let offset = body.len() as u32;
        body.extend_from_slice(b"PK\x03\x04");
        body.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        body.extend_from_slice(&0u32.to_le_bytes()); // crc (unused here)
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(&(name.len() as u16).to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(name.as_bytes());
        body.extend_from_slice(data);

        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = body.len() as u32;
    let mut out = body;
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_zip_round_trips() {
        let bytes = stored_zip(&[("a.txt", b"hello"), ("dir/b.txt", b"world")]);
        let zip = Zip::new(&bytes).expect("valid zip");
        let names: Vec<&str> = zip.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "dir/b.txt"]);
        let first = zip.read_text(&zip.entries[0]).unwrap();
        assert_eq!(first, "hello");
        assert!(Zip::new(b"not a zip at all").is_err());
    }
}
