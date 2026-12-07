//! What a program needs to run: its interpreter and shared libraries.

/// The interpreter (`PT_INTERP`) and the `DT_NEEDED` names of a 64-bit
/// little-endian ELF, or `None` for anything else (scripts, say).
pub fn deps(data: &[u8]) -> Option<(Option<String>, Vec<String>)> {
    let u16_at = |o: usize| Some(u16::from_le_bytes(data.get(o..o + 2)?.try_into().ok()?));
    let u32_at = |o: usize| Some(u32::from_le_bytes(data.get(o..o + 4)?.try_into().ok()?));
    let u64_at = |o: usize| Some(u64::from_le_bytes(data.get(o..o + 8)?.try_into().ok()?));
    let usize_at = |o: usize| usize::try_from(u64_at(o)?).ok();
    if data.get(..5)? != b"\x7fELF\x02" || data.get(5)? != &1 {
        return None;
    }
    let phoff = usize_at(0x20)?;
    let phentsize = usize::from(u16_at(0x36)?);
    let phnum = usize::from(u16_at(0x38)?);
    let mut loads = Vec::new();
    let (mut dynamic, mut interp) = (None, None);
    for i in 0..phnum {
        let o = phoff + i * phentsize;
        let (off, vaddr, filesz) = (u64_at(o + 8)?, u64_at(o + 16)?, u64_at(o + 32)?);
        match u32_at(o)? {
            // PT_LOAD
            1 => loads.push((vaddr, off, filesz)),
            // PT_DYNAMIC
            2 => dynamic = Some((usize::try_from(off).ok()?, usize::try_from(filesz).ok()?)),
            // PT_INTERP
            3 => {
                let s =
                    data.get(usize::try_from(off).ok()?..usize::try_from(off + filesz).ok()?)?;
                interp = Some(String::from_utf8_lossy(s).trim_end_matches('\0').to_owned());
            }
            _ => {}
        }
    }
    let Some((dyn_off, dyn_len)) = dynamic else {
        return Some((interp, Vec::new()));
    };
    // DT_STRTAB is an address; find the file offset of the segment it is in.
    let to_offset = |v: u64| {
        loads
            .iter()
            .find(|(vaddr, _, size)| (*vaddr..vaddr + size).contains(&v))
            .and_then(|(vaddr, off, _)| usize::try_from(v - vaddr + off).ok())
    };
    let (mut needed, mut strtab) = (Vec::new(), None);
    for i in 0..dyn_len / 16 {
        let (tag, val) = (u64_at(dyn_off + i * 16)?, u64_at(dyn_off + i * 16 + 8)?);
        match tag {
            0 => break,
            1 => needed.push(val),
            5 => strtab = to_offset(val),
            _ => {}
        }
    }
    let strtab = strtab?;
    let names = needed
        .into_iter()
        .filter_map(|n| {
            let start = strtab + usize::try_from(n).ok()?;
            let len = data.get(start..)?.iter().position(|b| *b == 0)?;
            Some(String::from_utf8_lossy(&data[start..start + len]).into_owned())
        })
        .collect();
    Some((interp, names))
}

#[cfg(test)]
mod tests {
    use super::deps;

    /// A minimal ELF64: one `PT_LOAD` over the whole file, a `PT_INTERP`
    /// and a `PT_DYNAMIC` naming two libraries.
    fn elf() -> Vec<u8> {
        let mut f = vec![0u8; 0x200];
        f[..6].copy_from_slice(b"\x7fELF\x02\x01");
        f[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes());
        f[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        f[0x38..0x3A].copy_from_slice(&3u16.to_le_bytes());
        let ph = |f: &mut Vec<u8>, i: usize, kind: u32, off: u64, vaddr: u64, size: u64| {
            let o = 0x40 + i * 56;
            f[o..o + 4].copy_from_slice(&kind.to_le_bytes());
            f[o + 8..o + 16].copy_from_slice(&off.to_le_bytes());
            f[o + 16..o + 24].copy_from_slice(&vaddr.to_le_bytes());
            f[o + 32..o + 40].copy_from_slice(&size.to_le_bytes());
        };
        ph(&mut f, 0, 1, 0, 0x1000, 0x200);
        ph(&mut f, 1, 3, 0x100, 0x1100, 28);
        ph(&mut f, 2, 2, 0x140, 0x1140, 48);
        f[0x100..0x11B].copy_from_slice(b"/lib/ld-linux-aarch64.so.1\0");
        // Strings at 0x180: "\0libc.so.6\0libm.so.6\0".
        f[0x180..0x195].copy_from_slice(b"\0libc.so.6\0libm.so.6\0");
        let dynent = |f: &mut Vec<u8>, i: usize, tag: u64, val: u64| {
            let o = 0x140 + i * 16;
            f[o..o + 8].copy_from_slice(&tag.to_le_bytes());
            f[o + 8..o + 16].copy_from_slice(&val.to_le_bytes());
        };
        dynent(&mut f, 0, 1, 1);
        dynent(&mut f, 1, 1, 11);
        dynent(&mut f, 2, 5, 0x1180);
        f
    }

    #[test]
    fn reads_interpreter_and_needed() {
        let (interp, needed) = deps(&elf()).unwrap();
        assert_eq!(interp.as_deref(), Some("/lib/ld-linux-aarch64.so.1"));
        assert_eq!(needed, ["libc.so.6", "libm.so.6"]);
    }

    #[test]
    fn scripts_are_not_elf() {
        assert!(deps(b"#!/bin/sh\n").is_none());
    }
}
