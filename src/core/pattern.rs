//! IDA-style byte signatures ("8B 0D ?? ?? ?? ?? 85 C9"), scanned relative to a module (the exe
//! has ASLR, so absolute addresses are never stored). Every signature the mod uses is
//! documented in docs/signatures.md.
//!
//! Modules are mapped images of this process: their headers and sections are always readable.

/// A PE section: `[start, start + size)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Range {
    pub start: usize,
    pub size: usize,
}

fn hex_digit(c: u8) -> Option<u32> {
    char::from(c).to_digit(16)
}

/// One element per byte; `None` = wildcard (`?` or `??`).
fn parse(sig: &str) -> Vec<Option<u8>> {
    let b = sig.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b' ' => i += 1,
            b'?' => {
                out.push(None);
                i += 1;
                if b.get(i) == Some(&b'?') {
                    i += 1;
                }
            }
            c => {
                // Like strtoul on (up to) two characters: the longest valid hex prefix, else 0.
                let v = match (hex_digit(c), b.get(i + 1).copied().and_then(hex_digit)) {
                    (Some(hi), Some(lo)) => hi * 16 + lo,
                    (Some(hi), None) => hi,
                    (None, _) => 0,
                };
                out.push(Some(v as u8));
                i += if i + 1 < b.len() { 2 } else { 1 };
            }
        }
    }
    out
}

/// # Safety
/// `addr` must be readable for 4 bytes.
unsafe fn read_u32(addr: usize) -> u32 {
    // SAFETY: guaranteed by the caller.
    unsafe { (addr as *const u32).read_unaligned() }
}

unsafe fn read_u16(addr: usize) -> u16 {
    // SAFETY: guaranteed by the caller.
    unsafe { (addr as *const u16).read_unaligned() }
}

/// `[start, size)` of the named PE section of a loaded module, or an empty range.
pub fn section(module: usize, name: &str) -> Range {
    if module == 0 {
        return Range::default();
    }
    // SAFETY: a loaded module's PE headers are mapped and readable.
    unsafe {
        if read_u16(module) != 0x5A4D {
            return Range::default(); // "MZ"
        }
        let nt = module + read_u32(module + 0x3C) as usize; // e_lfanew
        let sections = read_u16(nt + 6); // FileHeader.NumberOfSections
        let optional_size = read_u16(nt + 20) as usize; // FileHeader.SizeOfOptionalHeader
        let first = nt + 24 + optional_size; // IMAGE_FIRST_SECTION
        for i in 0..usize::from(sections) {
            let sec = first + i * 40; // sizeof(IMAGE_SECTION_HEADER)
            let raw = std::slice::from_raw_parts(sec as *const u8, 8);
            let len = raw.iter().position(|&c| c == 0).unwrap_or(8);
            if &raw[..len] == name.as_bytes() {
                return Range {
                    start: module + read_u32(sec + 12) as usize,
                    size: read_u32(sec + 8) as usize,
                };
            }
        }
    }
    Range::default()
}

/// All matches inside the named section (e.g. ".text"), at most `limit`.
pub fn find_all(module: usize, signature: &str, section_name: &str, limit: usize) -> Vec<usize> {
    let mut hits = Vec::new();
    let pat = parse(signature);
    let r = section(module, section_name);
    if pat.is_empty() || r.size < pat.len() {
        return hits;
    }
    // SAFETY: a section of a loaded image is mapped for its whole virtual size.
    let data = unsafe { std::slice::from_raw_parts(r.start as *const u8, r.size) };
    for (i, window) in data.windows(pat.len()).enumerate() {
        if window
            .iter()
            .zip(&pat)
            .all(|(b, p)| p.is_none_or(|p| p == *b))
        {
            hits.push(r.start + i);
            if hits.len() >= limit {
                break;
            }
        }
    }
    hits
}

/// The single match in `.text`, or `None` if there are none or more than one (ambiguous =
/// unsafe).
#[allow(dead_code)] // scanner API, unused by the current signatures (as in the C++ build)
pub fn find_unique(module: usize, signature: &str) -> Option<usize> {
    match find_all(module, signature, ".text", 2)[..] {
        [one] => Some(one),
        _ => None,
    }
}

/// Matches `signature` everywhere in `.text` and reads the 4-byte absolute address at
/// `operand_offset` of each match. Returns that address only if EVERY match agrees (inlined
/// copies of the same code are fine).
pub fn resolve_abs_operand(module: usize, signature: &str, operand_offset: usize) -> Option<usize> {
    let mut addr = 0;
    for h in find_all(module, signature, ".text", 256) {
        // SAFETY: the operand lies inside (or right after) a match in the mapped image.
        let v = unsafe { read_u32(h + operand_offset) } as usize;
        if addr == 0 {
            addr = v;
        } else if addr != v {
            return None; // inconsistent: the signature is ambiguous
        }
    }
    (addr != 0).then_some(addr)
}

/// Follows a rel32 displacement located at `at` (e.g. the operand of E8/E9): the target.
///
/// # Safety
/// `at` must be readable for 4 bytes (code of a loaded module).
#[allow(dead_code)] // scanner API, unused by the current signatures (as in the C++ build)
pub unsafe fn resolve_rel32(at: usize) -> usize {
    // SAFETY: guaranteed by the caller.
    let rel = unsafe { read_u32(at) } as i32;
    at.wrapping_add(4).wrapping_add_signed(rel as isize)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn parses_like_the_cpp_scanner() {
        assert_eq!(
            parse("8B 0D ?? ? 85"),
            vec![Some(0x8B), Some(0x0D), None, None, Some(0x85)]
        );
        assert_eq!(parse("E8"), vec![Some(0xE8)]);
        assert_eq!(parse("A"), vec![Some(0x0A)]);
    }
}
