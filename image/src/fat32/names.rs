use super::{entry_cluster, short_entry, short_name};
use crate::{invalid, regular::windows_path};
use std::collections::HashMap;
use std::io::{self, ErrorKind};

const UNITS: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
const LONG: u8 = 0x0f;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fat32Names {
    Strict,
    Long,
}

impl Fat32Names {
    pub(crate) fn validate(self, name: &str) -> io::Result<()> {
        if self == Self::Strict {
            short_name(name)?;
        }
        if name.is_empty()
            || matches!(name, "." | "..")
            || name.contains(['/', '\\', '\u{ffff}', '\u{fffe}'])
            || name.encode_utf16().count() > 255
            || !windows_path(name)
        {
            return Err(invalid("invalid FAT32 component"));
        }
        Ok(())
    }
}

fn checksum(alias: &[u8; 11]) -> u8 {
    alias
        .iter()
        .fold(0u8, |sum, &c| sum.rotate_right(1).wrapping_add(c))
}

fn short_text(name: &[u8; 11]) -> io::Result<String> {
    if !name.is_ascii() {
        return Err(invalid("unsupported FAT32 short-name encoding"));
    }
    let ascii = std::str::from_utf8(name).unwrap().to_ascii_uppercase();
    let mut text = ascii[..8].trim_end_matches(' ').to_owned();
    let ext = ascii[8..].trim_end_matches(' ');
    if !ext.is_empty() {
        text.push('.');
        text.push_str(ext);
    }
    if !short_name(&text)?.eq_ignore_ascii_case(name) {
        return Err(invalid("noncanonical FAT32 short name"));
    }
    Ok(text)
}

fn decode(slots: &[&[u8]], alias: &[u8; 11]) -> io::Result<String> {
    let sum = checksum(alias);
    let mut units = Vec::with_capacity(slots.len() * 13);
    for (index, slot) in slots.iter().rev().enumerate() {
        let mut ordinal = index as u8 + 1;
        if index + 1 == slots.len() {
            ordinal |= 0x40;
        }
        if slot[0] != ordinal || slot[12] != 0 || slot[13] != sum || slot[26..28] != [0, 0] {
            return Err(invalid("invalid VFAT ordinal, checksum or reserved field"));
        }
        for at in UNITS {
            units.push(u16::from_le_bytes([slot[at], slot[at + 1]]));
        }
    }
    if let Some(end) = units.iter().position(|&u| u == 0) {
        if end <= units.len() - 13 || units[end + 1..].iter().any(|&u| u != 0xffff) {
            return Err(invalid("invalid VFAT terminator or padding"));
        }
        units.truncate(end);
    }
    let name = String::from_utf16(&units).map_err(|_| invalid("invalid UTF-16 VFAT name"))?;
    Fat32Names::Long.validate(&name)?;
    Ok(name)
}

fn encode(name: &str, alias: &[u8; 11]) -> Vec<[u8; 32]> {
    let mut words: Vec<_> = name.encode_utf16().collect();
    if !words.len().is_multiple_of(13) {
        words.push(0);
        words.resize(words.len().next_multiple_of(13), 0xffff);
    }
    let sum = checksum(alias);
    let mut slots = Vec::new();
    for (i, units) in words.chunks_exact(13).enumerate().rev() {
        let mut slot = [0; 32];
        slot[0] = i as u8 + 1;
        if slots.is_empty() {
            slot[0] |= 0x40;
        }
        slot[11] = LONG;
        slot[13] = sum;
        for (at, unit) in UNITS.into_iter().zip(units) {
            slot[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
        slots.push(slot);
    }
    slots
}

fn conflict() -> io::Error {
    io::Error::new(ErrorKind::AlreadyExists, "conflicting FAT32 name or alias")
}

/// Checks an uppercased SOURCES name against the install image and split parts.
fn installation(name: &str) -> bool {
    matches!(name, "INSTALL.ESD" | "INSTALL.WIM")
        || name
            .strip_prefix("INSTALL")
            .and_then(|s| s.strip_suffix(".SWM"))
            .is_some_and(|n| n.bytes().all(|c| c.is_ascii_digit()))
}

/// Long mode can allocate a fresh split-part alias around an existing `INSTAL~n.SWM`.
fn potential_alias(name: &str, sources: bool, mode: Fat32Names) -> bool {
    let (stem, ext) = name.split_once('.').unwrap_or((name, ""));
    let Some((stem, suffix)) = stem.split_once('~') else {
        return false;
    };
    if stem.is_empty() || suffix.is_empty() || !suffix.bytes().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if sources {
        "INSTALL".starts_with(stem)
            && (matches!(ext, "ESD" | "WIM") || (mode == Fat32Names::Strict && ext == "SWM"))
    } else {
        mode == Fat32Names::Strict && "SOURCES".starts_with(stem) && ext.is_empty()
    }
}

// A short alias is reserved but must not resolve as a second directory path.
pub(super) struct Names {
    sources: bool,
    mode: Fat32Names,
    names: HashMap<String, Option<usize>>,
    suffixes: HashMap<(String, String), usize>,
    deleted: Vec<Range>,
    end: usize,
}

struct Range {
    start: usize,
    count: usize,
}

impl Names {
    /// Indexes existing entries, checking both names of each VFAT pair for conflicts.
    pub(super) fn read(bytes: &[u8], mode: Fat32Names, sources: bool) -> io::Result<Self> {
        let reserved =
            |name: &str| (sources && installation(name)) || potential_alias(name, sources, mode);
        let mut names = Self {
            sources,
            mode,
            names: HashMap::new(),
            suffixes: HashMap::new(),
            deleted: Vec::new(),
            end: bytes.len() / 32,
        };
        let mut fragments = Vec::new();
        for (index, entry) in bytes.chunks_exact(32).enumerate() {
            if entry[0] == 0 {
                names.end = index;
                break;
            }
            if entry[0] == 0xe5 {
                if !fragments.is_empty() {
                    return Err(invalid("orphaned VFAT fragments"));
                }
                if let Some(last) = names.deleted.last_mut()
                    && last.start + last.count == index
                {
                    last.count += 1;
                } else {
                    names.deleted.push(Range {
                        start: index,
                        count: 1,
                    });
                }
                continue;
            }
            if entry[11] == LONG {
                if mode == Fat32Names::Strict || fragments.len() == 20 {
                    return Err(invalid("unsupported or excessive VFAT name slots"));
                }
                fragments.push(entry);
                continue;
            }
            let alias: &[u8; 11] = entry[..11].try_into().unwrap();
            if entry[0] == b'.' {
                let valid = match index {
                    0 => alias == b".          ",
                    1 => alias == b"..         ",
                    _ => false,
                };
                if !valid || !fragments.is_empty() || entry[11] != 0x10 || entry[28..32] != [0; 4] {
                    return Err(invalid("invalid FAT32 dot entry"));
                }
                continue;
            }
            let short = short_text(alias)?;
            let full = if fragments.is_empty() {
                short.clone()
            } else {
                decode(&fragments, alias)?.to_uppercase()
            };
            fragments.clear();
            if reserved(&short) || (full != short && reserved(&full)) {
                return Err(conflict());
            }
            names.record(short, full, index)?;
        }
        if !fragments.is_empty() {
            return Err(invalid("unterminated VFAT sequence"));
        }
        if let Some(last) = names.deleted.last()
            && last.start + last.count == names.end
        {
            names.end = last.start;
            names.deleted.pop();
        }
        Ok(names)
    }

    fn record(&mut self, short: String, full: String, index: usize) -> io::Result<()> {
        if short != full && self.names.insert(short, None).is_some() {
            return Err(conflict());
        }
        if self.names.insert(full, Some(index)).is_some() {
            return Err(conflict());
        }
        Ok(())
    }

    pub(super) fn directory(&self, bytes: &[u8], name: &str) -> io::Result<Option<u32>> {
        let index = match self.names.get(&name.to_uppercase()) {
            None => return Ok(None),
            Some(None) => return Err(conflict()),
            Some(Some(index)) => *index,
        };
        let entry = &bytes[index * 32..][..32];
        if entry[11] != 0x10 || entry[28..32] != [0; 4] {
            return Err(conflict());
        }
        Ok(Some(entry_cluster(entry)))
    }

    fn alias(&mut self, name: &str) -> io::Result<[u8; 11]> {
        let clean = |part: &str, max| {
            part.chars()
                .filter(|&c| c != ' ' && c != '.')
                .take(max)
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_uppercase()
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        };
        let (base, ext) = name.rsplit_once('.').unwrap_or((name, ""));
        let mut base = clean(base, 6);
        if base.is_empty() {
            base.push('_');
        }
        let ext = clean(ext, 3);
        let next = self
            .suffixes
            .entry((base.clone(), ext.clone()))
            .or_insert(1);
        while *next <= 65_535 {
            let suffix = format!("~{next}");
            *next += 1;
            let mut candidate = base[..base.len().min(8 - suffix.len())].to_owned() + &suffix;
            if !ext.is_empty() {
                candidate.push('.');
                candidate.push_str(&ext);
            }
            // Only change aliases that would be rejected when reopening SOURCES.
            if self.sources && potential_alias(&candidate, true, self.mode) {
                candidate.replace_range(..1, "_");
            }
            if !self.names.contains_key(&candidate) {
                return short_name(&candidate);
            }
        }
        Err(invalid("FAT32 alias space exhausted"))
    }

    pub(super) fn prepare(
        &mut self,
        name: &str,
        attrs: u8,
        first: u32,
        size: u32,
    ) -> io::Result<(usize, Vec<[u8; 32]>)> {
        self.mode.validate(name)?;
        let full = name.to_uppercase();
        if potential_alias(&full, self.sources, self.mode) || self.names.contains_key(&full) {
            return Err(conflict());
        }
        let (alias, mut slots) = match short_name(name) {
            Ok(alias) => (alias, Vec::new()),
            Err(error) if self.mode == Fat32Names::Strict => return Err(error),
            Err(_) => {
                let alias = self.alias(name)?;
                (alias, encode(name, &alias))
            }
        };
        slots.push(short_entry(&alias, attrs, first, size));
        let count = slots.len();
        let start = if let Some(run) = self.deleted.iter_mut().find(|r| r.count >= count) {
            let start = run.start;
            run.start += count;
            run.count -= count;
            start
        } else {
            let start = self.end;
            self.end += count;
            start
        };
        self.record(short_text(&alias)?, full, start + count - 1)?;
        Ok((start, slots))
    }

    pub(super) fn end(&self) -> usize {
        self.end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_wim_keeps_its_normal_alias() {
        let mut names = Names::read(&[], Fat32Names::Long, true).unwrap();
        assert_eq!(names.alias("INDEXFILE.WIM").unwrap(), *b"INDEXF~1WIM");
    }

    #[test]
    fn generated_installer_alias_can_be_reopened() {
        let mut names = Names::read(&[], Fat32Names::Long, true).unwrap();
        let (_, slots) = names.prepare("INSTALLER.WIM", 0x20, 0, 0).unwrap();
        Names::read(slots.as_flattened(), Fat32Names::Long, true).unwrap();
    }

    #[test]
    fn sources_reserve_install_images_but_allow_boot_wim() {
        for mode in [Fat32Names::Strict, Fat32Names::Long] {
            for alias in [
                b"INSTALL ESD",
                b"iNsTaLl EsD",
                b"iNsTaL~1eSd",
                b"INSTALL WIM",
                b"INSTAL~1WIM",
                b"INSTALL2SWM",
            ] {
                let entry = short_entry(alias, 0x20, 0, 0);
                let error = Names::read(&entry, mode, true).err().unwrap();
                assert_eq!(error.kind(), ErrorKind::AlreadyExists);
                assert!(Names::read(&entry, mode, false).is_ok());
            }
            for allowed in [
                b"BOOT    WIM",
                b"~TEMP   ESD",
                b"I~NOT   WIM",
                b"INSTAL~ ESD",
            ] {
                let entry = short_entry(allowed, 0x20, 0, 0);
                assert!(Names::read(&entry, mode, true).is_ok());
            }
        }
    }

    #[test]
    fn sources_check_both_vfat_names_and_short_aliases() {
        for (name, alias) in [
            ("InStAlL.eSd", b"OTHER   ESD"),
            ("iNsTaL~1.eSd", b"OTHER   ESD"),
            ("Other.esd", b"install esd"),
            ("Other.esd", b"instal~1EsD"),
        ] {
            let mut slots = encode(name, alias);
            slots.push(short_entry(alias, 0x20, 0, 0));
            let error = Names::read(slots.as_flattened(), Fat32Names::Long, true)
                .err()
                .unwrap();
            assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        }
        let explicit = short_entry(b"INSTAL~1SWM", 0x20, 0, 0);
        assert!(Names::read(&explicit, Fat32Names::Long, true).is_ok());
        assert!(Names::read(&explicit, Fat32Names::Strict, true).is_err());
    }

    #[test]
    fn only_canonical_dot_entries_are_skipped() {
        let dot = short_entry(b".          ", 0x10, 3, 0);
        let parent = short_entry(b"..         ", 0x10, 0, 0);
        let bad = short_entry(b".OTHER  ESD", 0x10, 3, 0);
        let file = short_entry(b".          ", 0x20, 3, 0);
        for mode in [Fat32Names::Strict, Fat32Names::Long] {
            assert!(Names::read([dot, parent].as_flattened(), mode, true).is_ok());
            for entries in [[bad, parent], [dot, bad], [parent, dot], [file, parent]] {
                assert!(Names::read(entries.as_flattened(), mode, true).is_err());
            }
        }
    }

    #[test]
    fn utf16_pair_across_slots_and_malformed_sequences() {
        let name = "123456789012\u{1f680}x";
        let alias = *b"123456~1TXT";
        let slots = encode(name, &alias);
        let parse = |items: &[[u8; 32]]| {
            let refs: Vec<_> = items.iter().map(|s| s.as_slice()).collect();
            decode(&refs, &alias)
        };
        assert_eq!(parse(&slots).unwrap(), name);
        for (index, at) in [(0, 0), (1, 13), (0, 12), (0, 26), (0, 7), (0, 2)] {
            let mut bad = slots.clone();
            bad[index][at] ^= 0x7f;
            assert!(parse(&bad).is_err());
        }
        assert!(Fat32Names::Long.validate(&"a".repeat(256)).is_err());
        assert!(Fat32Names::Long.validate(&"a".repeat(255)).is_ok());
    }
}
