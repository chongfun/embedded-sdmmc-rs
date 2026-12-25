//! FAT-specific volume support.

use core::convert::TryFrom;
use core::ops::{ControlFlow, Range};

use byteorder::{ByteOrder, LittleEndian};

use crate::{
    Attributes, Block, BlockCache, BlockCount, BlockDevice, BlockIdx, ClusterId, DirEntry,
    DirectoryInfo, Error, LfnBuffer, ShortFileName, TimeSource, Timestamp, VolumeType, debug,
    fat::{
        Bpb, Fat16Info, Fat32Info, FatSpecificInfo, FatType, InfoSector, OnDiskDirEntry,
        RESERVED_ENTRIES,
    },
    filesystem::{FilenameError, validate_long_filename},
    trace, warn,
};
use heapless::Vec;

const MAX_LFN_ENTRIES: usize = 20;
const MAX_LFN_SLOTS: usize = MAX_LFN_ENTRIES + 1;
const LFN_CHARS_PER_ENTRY: usize = 13;

#[derive(Clone, Copy, Debug)]
struct DirectorySlot {
    block: BlockIdx,
    offset: u32,
}

struct PendingLfnSlots {
    slots: Vec<DirectorySlot, MAX_LFN_ENTRIES>,
    checksum: u8,
    next_sequence: u8,
    active: bool,
}

/// Map one character of a long name into what an 8.3 alias can hold.
///
/// The result is always ASCII. A short name is eleven raw bytes with no
/// encoding attached, so anything outside ASCII would be guesswork -- and one
/// byte in particular, `0xE5`, means "this entry is deleted", which a name
/// beginning with `å` would otherwise produce. Nothing is lost by flattening:
/// the long name keeps the user's spelling, and the alias exists only so the
/// entry has a short name at all.
fn basis_byte(c: char) -> u8 {
    match c {
        c if c.is_ascii_lowercase() => c.to_ascii_uppercase() as u8,
        '\u{0000}'..='\u{001F}'
        | '"'
        | '*'
        | '+'
        | ','
        | '/'
        | ':'
        | ';'
        | '<'
        | '='
        | '>'
        | '?'
        | '['
        | '\\'
        | ']'
        | '|' => b'_',
        c if !c.is_ascii() => b'_',
        c => c as u8,
    }
}

/// Split a long name into the stem and extension an alias is built from.
///
/// Spaces and interior dots go: FAT allows neither, and dropping them is what
/// makes `A Real Book.epub` read as `AREALBO` rather than `A_REAL_`.
fn short_name_basis(long_name: &str) -> (Vec<u8, 8>, Vec<u8, 3>) {
    let (stem, ext) = match long_name.rfind('.') {
        Some(i) if i > 0 => (&long_name[..i], &long_name[i + 1..]),
        _ => (long_name, ""),
    };
    let mut base = Vec::<u8, 8>::new();
    for c in stem.chars().filter(|c| *c != '.' && *c != ' ') {
        if base.push(basis_byte(c)).is_err() {
            break;
        }
    }
    if base.is_empty() {
        let _ = base.push(b'_');
    }
    let mut extension = Vec::<u8, 3>::new();
    for c in ext.chars().filter(|c| *c != '.' && *c != ' ') {
        if extension.push(basis_byte(c)).is_err() {
            break;
        }
    }
    (base, extension)
}

/// A 16-bit digest of the long name, used to spread aliases out once the
/// readable `~N` forms are gone. Only determinism matters here.
fn long_name_digest(long_name: &str) -> u16 {
    let mut hash: u16 = 0x1505;
    for b in long_name.as_bytes() {
        hash = hash.rotate_left(5) ^ u16::from(*b);
    }
    hash
}

/// Assemble `BASE.EXT` from parts that are already ASCII.
///
/// Eight characters of base, a dot and three of extension is twelve, which is
/// the buffer, so nothing here can overflow.
fn assemble_alias(base: &[u8], ext: &[u8]) -> heapless::String<12> {
    let mut out = heapless::String::<12>::new();
    for &b in base.iter().take(8) {
        let _ = out.push(b as char);
    }
    if !ext.is_empty() {
        let _ = out.push('.');
        for &b in ext.iter().take(3) {
            let _ = out.push(b as char);
        }
    }
    out
}

/// `BASE~N`, with the base shortened to leave room for the tail.
fn compose_alias(base: &[u8], ext: &[u8], tail: u32) -> heapless::String<12> {
    use core::fmt::Write;
    let mut suffix = heapless::String::<8>::new();
    let _ = write!(suffix, "~{tail}");
    let keep = 8usize.saturating_sub(suffix.len()).max(1);

    let mut stem = Vec::<u8, 8>::new();
    for &b in base.iter().take(keep) {
        let _ = stem.push(b);
    }
    for b in suffix.bytes() {
        let _ = stem.push(b);
    }
    assemble_alias(&stem, ext)
}

/// `BBHHHH~1`: two characters of base, four hex digits of digest, and a tail.
///
/// Once the readable forms are taken this is what the search moves to. It
/// gives 65536 candidates for one directory rather than the 999 a decimal tail
/// allows, which matters for a library that expects to hold thousands of books
/// whose names may share an opening.
fn compose_hashed_alias(base: &[u8], ext: &[u8], digest: u16) -> heapless::String<12> {
    use core::fmt::Write;
    let mut stem = Vec::<u8, 8>::new();
    for &b in base.iter().take(2) {
        let _ = stem.push(b);
    }
    let mut hex = heapless::String::<8>::new();
    let _ = write!(hex, "{digest:04X}~1");
    for b in hex.bytes() {
        let _ = stem.push(b);
    }
    assemble_alias(&stem, ext)
}

/// Match a long-name entry's code units off the end of `remaining`.
///
/// `words` must arrive in reverse order, because a long name is compared from
/// its end: the entries come off the disk last-chunk-first, and within a chunk
/// the last code unit is the one furthest along the name.
///
/// Anything above U+FFFF is stored as a high/low surrogate pair, so walking
/// backwards we meet the low half first and have to hold it until its high
/// half turns up. That may not happen until the next entry -- 13 code units
/// per entry does not respect character boundaries -- which is why the pending
/// half is owned by the caller and lives across calls.
/// Take `c` off the end of `s`, optionally ignoring ASCII case.
fn strip_last_char(s: &str, c: char, fold_case: bool) -> Option<&str> {
    let last = s.chars().next_back()?;
    let same = if fold_case {
        // Simple case *mapping*, not Unicode case folding: two scalars are the
        // same name if lowercasing them agrees. That covers the accented
        // Latin, Greek and Cyrillic pairs an ASCII fold misses, and costs a
        // table already in core rather than a dependency.
        //
        // It is not the whole of Unicode. Characters that fold together
        // without lowercasing to the same scalar still compare as different --
        // Greek final sigma is the standard example, since lowercase sigma and
        // final sigma are both already lowercase. Closing that needs real
        // case-folding tables, which is a bigger thing than this crate should
        // carry; what is documented is what is done.
        last == c || last.to_lowercase().eq(c.to_lowercase())
    } else {
        last == c
    };
    same.then(|| &s[..s.len() - last.len_utf8()])
}

/// With `fold_case`, ASCII letters compare equal regardless of case. FAT
/// treats a directory's long and short names as one namespace in which case
/// differences are collisions rather than distinctions, so creating a name
/// needs that comparison even though looking one up does not.
///
/// Returns `false` if this is not the name we are looking for.
fn strip_lfn_words(
    words: impl Iterator<Item = u16>,
    remaining: &mut &str,
    pending_low: &mut Option<u16>,
    fold_case: bool,
) -> bool {
    for word in words {
        let c = if (0xDC00..=0xDFFF).contains(&word) {
            // Low half. Its high half is the next word we will see.
            *pending_low = Some(word);
            continue;
        } else if (0xD800..=0xDBFF).contains(&word) {
            let Some(low) = pending_low.take() else {
                // A high half with nothing to pair it with: not a name we can
                // have written.
                return false;
            };
            let code_point =
                0x1_0000u32 + (((u32::from(word) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
            match char::from_u32(code_point) {
                Some(c) => c,
                None => return false,
            }
        } else {
            if pending_low.is_some() {
                // A low half followed by something that cannot complete it.
                return false;
            }
            match char::from_u32(u32::from(word)) {
                Some(c) => c,
                None => return false,
            }
        };
        let Some(r) = strip_last_char(remaining, c, fold_case) else {
            return false;
        };
        *remaining = r;
    }
    true
}

/// Whether one long-name entry's words spell `name`, ignoring case, the way
/// [`FatVolume::name_is_taken`] compares a long name with a created one.
fn long_name_spells(words: &[u16; LFN_CHARS_PER_ENTRY], name: &ShortFileName) -> bool {
    use core::fmt::Write as _;
    // Eleven Latin-1 characters and a dot fit in 23 bytes of UTF-8.
    let mut spelled = heapless::String::<24>::new();
    if write!(spelled, "{}", name).is_err() {
        return false;
    }
    let mut remaining = spelled.as_str();
    let mut pending_low = None;
    strip_lfn_words(
        words
            .iter()
            .rev()
            .skip_while(|w| **w == 0xFFFF)
            .skip_while(|w| **w == 0x0000)
            .copied(),
        &mut remaining,
        &mut pending_low,
        true,
    ) && remaining.is_empty()
}

impl PendingLfnSlots {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            checksum: 0,
            next_sequence: 0,
            active: false,
        }
    }

    fn clear(&mut self) {
        self.slots.clear();
        self.active = false;
        self.next_sequence = 0;
    }

    fn observe(&mut self, entry: &OnDiskDirEntry<'_>, slot: DirectorySlot) {
        let Some((is_start, sequence, checksum, _)) = entry.lfn_contents() else {
            self.clear();
            return;
        };
        if is_start && (1..=MAX_LFN_ENTRIES as u8).contains(&sequence) {
            self.clear();
            self.active = true;
            self.checksum = checksum;
            self.next_sequence = sequence - 1;
            let _ = self.slots.push(slot);
        } else if self.active
            && checksum == self.checksum
            && sequence != 0
            && sequence == self.next_sequence
        {
            self.next_sequence -= 1;
            let _ = self.slots.push(slot);
        } else {
            self.clear();
        }
    }

    fn belongs_to(&self, short_name: &ShortFileName) -> bool {
        self.active && self.next_sequence == 0 && self.checksum == short_name.csum()
    }
}

/// An MS-DOS 11 character volume label.
///
/// ISO-8859-1 encoding is assumed. Trailing spaces are trimmed. Reserved
/// characters are not allowed. There is no file extension, unlike with a
/// filename.
///
/// Volume labels can be found in the BIOS Parameter Block, and in a root
/// directory entry with the 'Volume Label' bit set. Both places should have the
/// same contents, but they can get out of sync.
///
/// MS-DOS FDISK would show you the one in the BPB, but DIR would show you the
/// one in the root directory.
#[cfg_attr(feature = "defmt-log", derive(defmt::Format))]
#[derive(PartialEq, Eq, Clone)]
pub struct VolumeName {
    pub(crate) contents: [u8; Self::TOTAL_LEN],
}

impl VolumeName {
    const TOTAL_LEN: usize = 11;

    /// Get name
    pub fn name(&self) -> &[u8] {
        let mut bytes = &self.contents[..];
        while let [rest @ .., last] = bytes {
            if last.is_ascii_whitespace() {
                bytes = rest;
            } else {
                break;
            }
        }
        bytes
    }

    /// Create a new MS-DOS volume label.
    pub fn create_from_str(name: &str) -> Result<VolumeName, FilenameError> {
        let mut sfn = VolumeName {
            contents: [b' '; Self::TOTAL_LEN],
        };

        let mut idx = 0;
        for ch in name.chars() {
            match ch {
                // Microsoft say these are the invalid characters
                '\u{0000}'..='\u{001F}'
                | '"'
                | '*'
                | '+'
                | ','
                | '/'
                | ':'
                | ';'
                | '<'
                | '='
                | '>'
                | '?'
                | '['
                | '\\'
                | ']'
                | '.'
                | '|' => {
                    return Err(FilenameError::InvalidCharacter);
                }
                x if x > '\u{00FF}' => {
                    // We only handle ISO-8859-1 which is Unicode Code Points
                    // \U+0000 to \U+00FF. This is above that.
                    return Err(FilenameError::InvalidCharacter);
                }
                _ => {
                    let b = ch as u8;
                    if idx < Self::TOTAL_LEN {
                        sfn.contents[idx] = b;
                    } else {
                        return Err(FilenameError::NameTooLong);
                    }
                    idx += 1;
                }
            }
        }
        if idx == 0 {
            return Err(FilenameError::FilenameEmpty);
        }
        Ok(sfn)
    }

    /// Convert to a Short File Name
    ///
    /// # Safety
    ///
    /// Volume Labels can contain things that Short File Names cannot, so only
    /// do this conversion if you are creating the name of a directory entry
    /// with the 'Volume Label' attribute.
    pub unsafe fn to_short_filename(self) -> ShortFileName {
        ShortFileName {
            contents: self.contents,
        }
    }
}

impl core::fmt::Display for VolumeName {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let mut printed = 0;
        for &c in self.name().iter() {
            // converting a byte to a codepoint means you are assuming
            // ISO-8859-1 encoding, because that's how Unicode was designed.
            write!(f, "{}", c as char)?;
            printed += 1;
        }
        if let Some(mut width) = f.width() {
            if width > printed {
                width -= printed;
                for _ in 0..width {
                    write!(f, "{}", f.fill())?;
                }
            }
        }
        Ok(())
    }
}

impl core::fmt::Debug for VolumeName {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "VolumeName(\"{}\")", self)
    }
}

fn serialize_lfn_entry(sequence: u8, is_last: bool, checksum: u8, name: &[u16]) -> [u8; 32] {
    debug_assert!(!name.is_empty());
    debug_assert!(name.len() <= LFN_CHARS_PER_ENTRY);

    let mut units = [0xFFFFu16; LFN_CHARS_PER_ENTRY];
    units[..name.len()].copy_from_slice(name);
    if name.len() < units.len() {
        units[name.len()] = 0;
    }

    let mut raw = [0u8; 32];
    raw[0] = sequence | if is_last { 0x40 } else { 0 };
    raw[11] = Attributes::LFN;
    raw[12] = 0;
    raw[13] = checksum;
    raw[26] = 0;
    raw[27] = 0;
    for (unit, offsets) in units
        .iter()
        .zip([1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30])
    {
        raw[offsets..offsets + 2].copy_from_slice(&unit.to_le_bytes());
    }
    raw
}

fn write_directory_slot<D>(
    block_cache: &mut BlockCache<D>,
    slot: DirectorySlot,
    raw: &[u8; 32],
) -> Result<(), Error<D::Error>>
where
    D: BlockDevice,
{
    let block = block_cache
        .read_mut(slot.block)
        .map_err(Error::DeviceError)?;
    let start = usize::try_from(slot.offset).map_err(|_| Error::ConversionError)?;
    block[start..start + OnDiskDirEntry::LEN].copy_from_slice(raw);
    block_cache.write_back().map_err(Error::DeviceError)
}

/// Whether a directory slot holds exactly `raw`, read from the disk. After a
/// failed write the cache has already dropped the sector, so this is the
/// disk's answer and not the cache's.
fn directory_slot_holds<D>(
    block_cache: &mut BlockCache<D>,
    slot: DirectorySlot,
    raw: &[u8; 32],
) -> Result<bool, Error<D::Error>>
where
    D: BlockDevice,
{
    let block = block_cache.read(slot.block).map_err(Error::DeviceError)?;
    let start = usize::try_from(slot.offset).map_err(|_| Error::ConversionError)?;
    Ok(block[start..start + OnDiskDirEntry::LEN] == raw[..])
}

/// Retire a directory entry by marking each of its slots deleted.
///
/// `slots` arrives as it sits on the disk: the long-name entries first, then
/// the short entry they belong to. They are marked in the opposite order,
/// because these are separate sector writes and any of them can fail.
///
/// The short entry is what makes the file exist. Marking it first makes it the
/// commit point: fail before it and nothing has changed, so the entry is
/// wholly intact; fail after it and the file is wholly gone, which is what the
/// caller asked for. Marking the long-name entries first would instead put the
/// failure in the middle -- a live file whose long name had been partly erased,
/// findable by neither name it used to answer to.
///
/// A failure after the commit point leaves long-name entries with no short
/// entry behind them. Readers already skip those, so nothing is misread; they
/// are wasted directory slots until something reclaims them. That is the
/// lesser of the two failures, and the reason the delete still reports success:
/// the name the caller asked to remove is gone.
fn mark_directory_slots_deleted<D>(
    block_cache: &mut BlockCache<D>,
    slots: &[DirectorySlot],
) -> Result<(), Error<D::Error>>
where
    D: BlockDevice,
{
    let Some((short_slot, lfn_slots)) = slots.split_last() else {
        return Ok(());
    };

    // The commit point. Its failure is the caller's failure.
    mark_one_slot_deleted(block_cache, short_slot)?;

    // Past here the entry is gone whatever happens; what is left is tidying.
    for slot in lfn_slots {
        if mark_one_slot_deleted(block_cache, slot).is_err() {
            break;
        }
    }
    Ok(())
}

fn mark_one_slot_deleted<D>(
    block_cache: &mut BlockCache<D>,
    slot: &DirectorySlot,
) -> Result<(), Error<D::Error>>
where
    D: BlockDevice,
{
    {
        let block = block_cache
            .read_mut(slot.block)
            .map_err(Error::DeviceError)?;
        let start = usize::try_from(slot.offset).map_err(|_| Error::ConversionError)?;
        block[start] = 0xE5;
        block_cache.write_back().map_err(Error::DeviceError)?;
    }
    Ok(())
}

/// Identifies a FAT16 or FAT32 Volume on the disk.
#[cfg_attr(feature = "defmt-log", derive(defmt::Format))]
#[derive(Debug, PartialEq, Eq)]
pub struct FatVolume {
    /// The block number of the start of the partition. All other BlockIdx values are relative to this.
    pub(crate) lba_start: BlockIdx,
    /// The number of blocks in this volume
    pub(crate) num_blocks: BlockCount,
    /// The name of this volume
    pub(crate) name: VolumeName,
    /// Number of 512 byte blocks (or Blocks) in a cluster
    pub(crate) blocks_per_cluster: u8,
    /// The block the data starts in. Relative to start of partition (so add
    /// `self.lba_offset` before passing to volume manager)
    pub(crate) first_data_block: BlockCount,
    /// The block the FAT starts in. Relative to start of partition (so add
    /// `self.lba_offset` before passing to volume manager)
    pub(crate) fat_start: BlockCount,
    /// The block the second FAT starts in. Relative to start of partition (so add
    /// `self.lba_offset` before passing to volume manager)
    pub(crate) second_fat_start: Option<BlockCount>,
    /// Expected number of free clusters
    pub(crate) free_clusters_count: Option<u32>,
    /// Whether free-space accounting changed after mounting. Unknown or
    /// invalid FSInfo values alone must not force a write on a read-only close.
    pub(crate) fsinfo_dirty: bool,
    /// Number of the next expected free cluster
    pub(crate) next_free_cluster: Option<ClusterId>,
    /// The two longest runs of clusters searched and found in use since
    /// mounting. They do not touch, and an empty one is unused.
    pub(crate) known_full: [Range<u32>; 2],
    /// Total number of clusters
    pub(crate) cluster_count: u32,
    /// Type of FAT
    pub(crate) fat_specific_info: FatSpecificInfo,
}

impl FatVolume {
    /// Write a new entry in the FAT
    pub fn update_info_sector<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        match &self.fat_specific_info {
            FatSpecificInfo::Fat16(_) => {
                // FAT16 volumes don't have an info sector
            }
            FatSpecificInfo::Fat32(fat32_info) => {
                if !self.fsinfo_dirty {
                    return Ok(());
                }
                trace!("Reading info sector");
                let block = block_cache
                    .read_mut(fat32_info.info_location)
                    .map_err(Error::DeviceError)?;
                // The unknown-count sentinel must replace a stale count, but
                // an unchanged (possibly read-only) volume needs no write.
                let count = self.free_clusters_count.unwrap_or(u32::MAX).to_le_bytes();
                let next = self.next_free_cluster.map(|c| c.0.to_le_bytes());
                if &block[488..492] == count.as_slice()
                    && next
                        .as_ref()
                        .is_none_or(|value| &block[492..496] == value.as_slice())
                {
                    return Ok(());
                }
                block[488..492].copy_from_slice(&count);
                if let Some(next) = next {
                    block[492..496].copy_from_slice(&next);
                }
                trace!("Writing info sector");
                block_cache.write_back()?;
            }
        }
        Ok(())
    }

    /// Get the type of FAT this volume is
    pub(crate) fn get_fat_type(&self) -> FatType {
        match &self.fat_specific_info {
            FatSpecificInfo::Fat16(_) => FatType::Fat16,
            FatSpecificInfo::Fat32(_) => FatType::Fat32,
        }
    }

    /// Remember that every cluster in `run` is in use. Runs that touch are
    /// joined, and the two longest are kept.
    fn note_full(&mut self, mut run: Range<u32>) {
        for known in &mut self.known_full {
            if run.start <= known.end && known.start <= run.end {
                run = known.start.min(run.start)..known.end.max(run.end);
                *known = 0..0;
            }
        }
        let [first, second] = &mut self.known_full;
        let shorter = if first.len() < second.len() {
            first
        } else {
            second
        };
        if run.len() > shorter.len() {
            *shorter = run;
        }
    }

    /// Take `cluster` out of the known full runs.
    ///
    /// Both sides of it are worth keeping. The next search goes up from here,
    /// and on a volume with no room above, it then starts again from the bottom.
    fn note_free(&mut self, cluster: ClusterId) {
        let mut runs = self.known_full.iter_mut();
        if let Some(known) = runs.find(|run| run.contains(&cluster.0)) {
            let above = cluster.0 + 1..known.end;
            known.end = cluster.0;
            self.note_full(above);
        }
    }

    /// The end of the known full run that `cluster` is in.
    fn known_full_until(&self, cluster: ClusterId) -> Option<ClusterId> {
        let mut runs = self.known_full.iter();
        runs.find(|run| run.contains(&cluster.0))
            .map(|run| ClusterId(run.end))
    }

    /// Write a new entry in the FAT
    pub(crate) fn update_fat<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        cluster: ClusterId,
        new_value: ClusterId,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        // Forget it before the write, since a write can land and still report
        // an error.
        if new_value == ClusterId::EMPTY {
            self.note_free(cluster);
        }
        let mut second_fat_block_num = None;
        match &self.fat_specific_info {
            FatSpecificInfo::Fat16(_fat16_info) => {
                let fat_offset = cluster.0 * 2;
                let this_fat_block_num = self.lba_start + self.fat_start.offset_bytes(fat_offset);
                if let Some(second_fat_start) = self.second_fat_start {
                    second_fat_block_num =
                        Some(self.lba_start + second_fat_start.offset_bytes(fat_offset));
                }
                let this_fat_ent_offset = (fat_offset % Block::LEN_U32) as usize;
                trace!("Reading FAT for update");
                let block = block_cache
                    .read_mut(this_fat_block_num)
                    .map_err(Error::DeviceError)?;
                // See <https://en.wikipedia.org/wiki/Design_of_the_FAT_file_system>
                let entry = match new_value {
                    ClusterId::INVALID => 0xFFF6,
                    ClusterId::BAD => 0xFFF7,
                    ClusterId::EMPTY => 0x0000,
                    ClusterId::END_OF_FILE => 0xFFFF,
                    _ => new_value.0 as u16,
                };
                LittleEndian::write_u16(
                    &mut block[this_fat_ent_offset..=this_fat_ent_offset + 1],
                    entry,
                );
            }
            FatSpecificInfo::Fat32(_fat32_info) => {
                // FAT32 => 4 bytes per entry
                let fat_offset = cluster.0 * 4;
                let this_fat_block_num = self.lba_start + self.fat_start.offset_bytes(fat_offset);
                if let Some(second_fat_start) = self.second_fat_start {
                    second_fat_block_num =
                        Some(self.lba_start + second_fat_start.offset_bytes(fat_offset));
                }
                let this_fat_ent_offset = (fat_offset % Block::LEN_U32) as usize;
                trace!("Reading FAT for update");
                let block = block_cache
                    .read_mut(this_fat_block_num)
                    .map_err(Error::DeviceError)?;
                let entry = match new_value {
                    ClusterId::INVALID => 0x0FFF_FFF6,
                    ClusterId::BAD => 0x0FFF_FFF7,
                    ClusterId::EMPTY => 0x0000_0000,
                    _ => new_value.0,
                };
                let existing =
                    LittleEndian::read_u32(&block[this_fat_ent_offset..=this_fat_ent_offset + 3]);
                let new = (existing & 0xF000_0000) | (entry & 0x0FFF_FFFF);
                LittleEndian::write_u32(
                    &mut block[this_fat_ent_offset..=this_fat_ent_offset + 3],
                    new,
                );
            }
        }
        trace!("Updating FAT");
        if let Some(duplicate) = second_fat_block_num {
            block_cache.write_back_with_duplicate(duplicate)?;
        } else {
            block_cache.write_back()?;
        }
        Ok(())
    }

    /// Look in the FAT to see which cluster comes next.
    pub(crate) fn next_cluster<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        cluster: ClusterId,
    ) -> Result<ClusterId, Error<D::Error>>
    where
        D: BlockDevice,
    {
        if cluster.0 > (u32::MAX / 4) {
            panic!("next_cluster called on invalid cluster {:x?}", cluster);
        }
        match &self.fat_specific_info {
            FatSpecificInfo::Fat16(_fat16_info) => {
                let fat_offset = cluster.0 * 2;
                let this_fat_block_num = self.lba_start + self.fat_start.offset_bytes(fat_offset);
                let this_fat_ent_offset = (fat_offset % Block::LEN_U32) as usize;
                trace!("Walking FAT");
                let block = block_cache.read(this_fat_block_num)?;
                let fat_entry =
                    LittleEndian::read_u16(&block[this_fat_ent_offset..=this_fat_ent_offset + 1]);
                match fat_entry {
                    0xFFF7 => {
                        // Bad cluster
                        Err(Error::BadCluster)
                    }
                    0xFFF8..=0xFFFF => {
                        // There is no next cluster
                        Err(Error::EndOfFile)
                    }
                    f => {
                        // Seems legit
                        Ok(ClusterId(u32::from(f)))
                    }
                }
            }
            FatSpecificInfo::Fat32(_fat32_info) => {
                let fat_offset = cluster.0 * 4;
                let this_fat_block_num = self.lba_start + self.fat_start.offset_bytes(fat_offset);
                let this_fat_ent_offset = (fat_offset % Block::LEN_U32) as usize;
                trace!("Walking FAT");
                let block = block_cache.read(this_fat_block_num)?;
                let fat_entry =
                    LittleEndian::read_u32(&block[this_fat_ent_offset..=this_fat_ent_offset + 3])
                        & 0x0FFF_FFFF;
                match fat_entry {
                    0x0000_0000 => {
                        // Jumped to free space
                        Err(Error::UnterminatedFatChain)
                    }
                    0x0FFF_FFF7 => {
                        // Bad cluster
                        Err(Error::BadCluster)
                    }
                    0x0000_0001 | 0x0FFF_FFF8..=0x0FFF_FFFF => {
                        // There is no next cluster
                        Err(Error::EndOfFile)
                    }
                    f => {
                        // Seems legit
                        Ok(ClusterId(f))
                    }
                }
            }
        }
    }

    /// Number of bytes in a cluster.
    pub(crate) fn bytes_per_cluster(&self) -> u32 {
        u32::from(self.blocks_per_cluster) * Block::LEN_U32
    }

    /// Converts a cluster number (or `Cluster`) to a block number (or
    /// `BlockIdx`). Gives an absolute `BlockIdx` you can pass to the
    /// volume manager.
    pub(crate) fn cluster_to_block(&self, cluster: ClusterId) -> BlockIdx {
        match &self.fat_specific_info {
            FatSpecificInfo::Fat16(fat16_info) => {
                let block_num = match cluster {
                    ClusterId::ROOT_DIR => fat16_info.first_root_dir_block,
                    ClusterId(c) => {
                        // FirstSectorofCluster = ((N – 2) * BPB_SecPerClus) + FirstDataSector;
                        let first_block_of_cluster =
                            BlockCount((c - 2) * u32::from(self.blocks_per_cluster));
                        self.first_data_block + first_block_of_cluster
                    }
                };
                self.lba_start + block_num
            }
            FatSpecificInfo::Fat32(fat32_info) => {
                let cluster_num = match cluster {
                    ClusterId::ROOT_DIR => fat32_info.first_root_dir_cluster.0,
                    c => c.0,
                };
                // FirstSectorofCluster = ((N – 2) * BPB_SecPerClus) + FirstDataSector;
                let first_block_of_cluster =
                    BlockCount((cluster_num - 2) * u32::from(self.blocks_per_cluster));
                self.lba_start + self.first_data_block + first_block_of_cluster
            }
        }
    }

    /// Finds a empty entry space and writes the new entry to it, allocates a new cluster if it's
    /// needed
    pub(crate) fn write_new_directory_entry<D, T>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        time_source: &T,
        dir_cluster: ClusterId,
        name: ShortFileName,
        attributes: Attributes,
        first_cluster: ClusterId,
    ) -> Result<DirEntry, Error<D::Error>>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        // Use the shared slot finder so ordinary short-name creation also
        // retires an orphaned LFN before reusing its deleted short slot.
        let slots = self.find_free_directory_slots(block_cache, dir_cluster, 1)?;
        let slot = slots[0];
        let entry = DirEntry::new(
            name,
            attributes,
            first_cluster,
            time_source.get_timestamp(),
            slot.block,
            slot.offset,
        );
        write_directory_slot(block_cache, slot, &entry.serialize(self.get_fat_type()))?;
        Ok(entry)
    }

    /// Write a VFAT long-file-name chain followed by its short-name entry.
    ///
    /// The caller supplies a unique 8.3 alias. Long-name entries are written
    /// first so an interrupted create cannot expose an SFN without its LFN.
    pub(crate) fn write_new_directory_entry_lfn<D, T>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        time_source: &T,
        dir_cluster: ClusterId,
        long_name: &str,
        short_name: ShortFileName,
        attributes: Attributes,
    ) -> Result<DirEntry, Error<D::Error>>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        let ctime = time_source.get_timestamp();
        self.write_directory_entry_lfn(
            block_cache,
            dir_cluster,
            long_name,
            short_name,
            attributes,
            ClusterId::EMPTY,
            0,
            ctime,
            ctime,
        )
    }

    /// Write a long-named directory entry describing a cluster chain that
    /// already exists.
    ///
    /// This is half of a same-volume move: it gives an existing chain a second
    /// name, and [`Self::delete_directory_entry`] then takes the first one
    /// away without touching the chain itself. Between those two writes the
    /// chain has two names, and a caller that crashes there must unlink one of
    /// them rather than delete it -- deleting reclaims clusters that both
    /// names still point at.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_linked_directory_entry_lfn<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        dir_cluster: ClusterId,
        long_name: &str,
        short_name: ShortFileName,
        source: &DirEntry,
    ) -> Result<DirEntry, Error<D::Error>>
    where
        D: BlockDevice,
    {
        self.write_directory_entry_lfn(
            block_cache,
            dir_cluster,
            long_name,
            short_name,
            source.attributes,
            source.cluster,
            source.size,
            source.ctime,
            source.mtime,
        )
    }

    /// Write a short-named directory entry describing a cluster chain that
    /// already exists: the 8.3 counterpart of
    /// [`Self::write_linked_directory_entry_lfn`], for a name that already is
    /// an 8.3 name and wants no long-name entries beside it.
    ///
    /// The same half of a move, with the same contract about the window
    /// between the link and the unlink. The entry takes two writes, as in
    /// [`Self::write_linked_directory_entries`]: whole under a free mark,
    /// then the mark lifted, so a torn sector shows a free slot or the whole
    /// entry.
    pub(crate) fn write_linked_directory_entry<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        dir_cluster: ClusterId,
        name: ShortFileName,
        source: &DirEntry,
    ) -> Result<DirEntry, Error<D::Error>>
    where
        D: BlockDevice,
    {
        let slots = self.find_free_directory_slots(block_cache, dir_cluster, 1)?;
        let slot = slots[0];
        let mut entry = DirEntry::new(
            name,
            source.attributes,
            source.cluster,
            source.ctime,
            slot.block,
            slot.offset,
        );
        entry.mtime = source.mtime;
        entry.size = source.size;
        let raw = entry.serialize(self.get_fat_type());
        let mut marked = raw;
        marked[0] = 0xE5;
        write_directory_slot(block_cache, slot, &marked)?;
        write_directory_slot(block_cache, slot, &raw)?;
        Ok(entry)
    }

    /// [`Self::write_linked_directory_entry`] for a set of names in one walk:
    /// each `Some` source in `sources` is linked under the name beside it in
    /// `names`, into the first free slots, with two writes per block filled.
    ///
    /// The first write lands every entry whole but for its first byte, left
    /// at `0xE5`, which is a free slot to every reader. The second flips the
    /// first bytes. A sector the card takes only the front of therefore
    /// shows a reader a free slot or a whole entry, and not a name standing
    /// over a cluster and size that are not the file's: the first write
    /// changes nothing a reader sees, and the second changes one byte per
    /// entry. One write per block would leave that window open at every
    /// byte of every entry in it.
    ///
    /// A failure part way leaves the entries written so far in place. Each
    /// is half of a move, recovered as any cut move is.
    pub(crate) fn write_linked_directory_entries<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        dir_cluster: ClusterId,
        names: &[ShortFileName],
        sources: &[Option<DirEntry>],
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        let fat_type = self.get_fat_type();
        let mut pending = names
            .iter()
            .zip(sources)
            .filter_map(|(name, source)| source.as_ref().map(|source| (*name, source)))
            .peekable();
        if pending.peek().is_none() {
            return Ok(());
        }
        let (mut current_cluster, root_block, blocks_per_step, fixed_root) =
            self.directory_walk_start(dir_cluster);
        let mut preceding_lfn: Option<DirectorySlot> = None;
        loop {
            let first_block = root_block.unwrap_or_else(|| self.cluster_to_block(current_cluster));
            for block_idx in first_block.range(blocks_per_step) {
                // If the previous block ended in an orphaned LFN and this
                // block starts with the deleted SFN slot, retire the LFN
                // before any replacement SFN can become visible.
                if let Some(orphan) = preceding_lfn {
                    let first_free = {
                        let block = block_cache.read(block_idx).map_err(Error::DeviceError)?;
                        !OnDiskDirEntry::new(&block[..OnDiskDirEntry::LEN]).is_valid()
                    };
                    if first_free {
                        mark_one_slot_deleted(block_cache, &orphan)?;
                        preceding_lfn = None;
                    }
                }
                // The slots filled in this block, and the first byte each
                // entry takes once the second write lands.
                let mut filled = [(0usize, 0u8); Block::LEN / OnDiskDirEntry::LEN];
                let mut count = 0;
                let block = block_cache
                    .read_mut(block_idx)
                    .map_err(Error::DeviceError)?;
                for index in 0..Block::LEN / OnDiskDirEntry::LEN {
                    let offset = index * OnDiskDirEntry::LEN;
                    let entry_bytes = &block[offset..offset + OnDiskDirEntry::LEN];
                    let disk_entry = OnDiskDirEntry::new(entry_bytes);
                    if disk_entry.is_valid() {
                        preceding_lfn = if disk_entry.is_lfn() {
                            Some(DirectorySlot {
                                block: block_idx,
                                offset: offset as u32,
                            })
                        } else {
                            None
                        };
                        continue;
                    }
                    let Some((name, source)) = pending.next() else {
                        break;
                    };
                    // Same-block cleanup shares the first staging write:
                    // old LFN is gone before the second write publishes SFNs.
                    if let Some(orphan) = preceding_lfn.take() {
                        debug_assert_eq!(orphan.block, block_idx);
                        block[orphan.offset as usize] = 0xE5;
                    }
                    let mut entry = DirEntry::new(
                        name,
                        source.attributes,
                        source.cluster,
                        source.ctime,
                        block_idx,
                        offset as u32,
                    );
                    entry.mtime = source.mtime;
                    entry.size = source.size;
                    let raw = entry.serialize(fat_type);
                    block[offset..offset + OnDiskDirEntry::LEN].copy_from_slice(&raw);
                    filled[count] = (offset, raw[0]);
                    count += 1;
                    block[offset] = 0xE5;
                }
                if count > 0 {
                    block_cache.write_back().map_err(Error::DeviceError)?;
                    let block = block_cache
                        .read_mut(block_idx)
                        .map_err(Error::DeviceError)?;
                    for (offset, first) in &filled[..count] {
                        block[*offset] = *first;
                    }
                    block_cache.write_back().map_err(Error::DeviceError)?;
                }
                if pending.peek().is_none() {
                    return Ok(());
                }
            }
            if fixed_root {
                return Err(Error::NotEnoughSpace);
            }
            current_cluster = match self.next_cluster(block_cache, current_cluster) {
                Ok(next) => next,
                Err(Error::EndOfFile) => {
                    self.alloc_cluster(block_cache, Some(current_cluster), true)?
                }
                Err(error) => return Err(error),
            };
        }
    }

    /// Where a walk over a directory's slots starts: its first cluster, the
    /// fixed FAT16 root's first block if it is that root, how many blocks to
    /// read before following the chain, and whether there is no chain.
    fn directory_walk_start(
        &self,
        dir_cluster: ClusterId,
    ) -> (ClusterId, Option<BlockIdx>, BlockCount, bool) {
        match &self.fat_specific_info {
            FatSpecificInfo::Fat16(info) if dir_cluster == ClusterId::ROOT_DIR => {
                let bytes = u32::from(info.root_entries_count) * OnDiskDirEntry::LEN_U32;
                (
                    ClusterId::ROOT_DIR,
                    Some(self.lba_start + info.first_root_dir_block),
                    BlockCount::from_bytes(bytes),
                    true,
                )
            }
            FatSpecificInfo::Fat16(_) => (
                dir_cluster,
                None,
                BlockCount(u32::from(self.blocks_per_cluster)),
                false,
            ),
            FatSpecificInfo::Fat32(info) => (
                if dir_cluster == ClusterId::ROOT_DIR {
                    info.first_root_dir_cluster
                } else {
                    dir_cluster
                },
                None,
                BlockCount(u32::from(self.blocks_per_cluster)),
                false,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_directory_entry_lfn<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        dir_cluster: ClusterId,
        long_name: &str,
        short_name: ShortFileName,
        attributes: Attributes,
        cluster: ClusterId,
        size: u32,
        ctime: Timestamp,
        mtime: Timestamp,
    ) -> Result<DirEntry, Error<D::Error>>
    where
        D: BlockDevice,
    {
        let utf16_len = validate_long_filename(long_name).map_err(Error::FilenameError)?;
        let lfn_count = utf16_len.div_ceil(LFN_CHARS_PER_ENTRY);
        let slots_needed = lfn_count + 1;
        let slots = self.find_free_directory_slots(block_cache, dir_cluster, slots_needed)?;

        let mut utf16 = [0u16; 255];
        for (dst, unit) in utf16.iter_mut().zip(long_name.encode_utf16()) {
            *dst = unit;
        }

        let checksum = short_name.csum();
        let mut written = 0;
        for disk_index in 0..lfn_count {
            let sequence = lfn_count - disk_index;
            let start = (sequence - 1) * LFN_CHARS_PER_ENTRY;
            let end = (start + LFN_CHARS_PER_ENTRY).min(utf16_len);
            let raw = serialize_lfn_entry(
                sequence as u8,
                disk_index == 0,
                checksum,
                &utf16[start..end],
            );
            if let Err(error) = write_directory_slot(block_cache, slots[disk_index], &raw) {
                // The failed slot may have landed; retire it with the rest,
                // so no stray long name is left to attach to a later entry.
                let _ = mark_directory_slots_deleted(block_cache, &slots[..=written]);
                return Err(error);
            }
            written += 1;
        }

        let short_slot = slots[lfn_count];
        let mut entry = DirEntry::new(
            short_name,
            attributes,
            cluster,
            ctime,
            short_slot.block,
            short_slot.offset,
        );
        entry.mtime = mtime;
        entry.size = size;
        let raw = entry.serialize(self.get_fat_type());
        if let Err(error) = write_directory_slot(block_cache, short_slot, &raw) {
            // The short entry is the commit, and an error writing it does not
            // mean it did not land. Read it back before undoing anything:
            // retiring the long name of an entry that did land leaves the
            // file answering only to its alias.
            return match directory_slot_holds(block_cache, short_slot, &raw) {
                Ok(true) => Ok(entry),
                Ok(false) => {
                    let _ = mark_directory_slots_deleted(block_cache, &slots[..written]);
                    Err(error)
                }
                // Long-name slots with no short entry after them are ignored
                // by every reader; ones taken from an entry that is there are
                // not. Leave them.
                Err(_) => Err(error),
            };
        }
        Ok(entry)
    }

    fn find_free_directory_slots<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        dir_cluster: ClusterId,
        slots_needed: usize,
    ) -> Result<Vec<DirectorySlot, MAX_LFN_SLOTS>, Error<D::Error>>
    where
        D: BlockDevice,
    {
        if slots_needed == 0 || slots_needed > MAX_LFN_SLOTS {
            return Err(Error::NotEnoughSpace);
        }

        let (mut current_cluster, root_block, blocks_per_step, fixed_root) =
            match &self.fat_specific_info {
                FatSpecificInfo::Fat16(info) if dir_cluster == ClusterId::ROOT_DIR => {
                    let bytes = u32::from(info.root_entries_count) * OnDiskDirEntry::LEN_U32;
                    (
                        ClusterId::ROOT_DIR,
                        Some(self.lba_start + info.first_root_dir_block),
                        BlockCount::from_bytes(bytes),
                        true,
                    )
                }
                FatSpecificInfo::Fat16(_) => (
                    dir_cluster,
                    None,
                    BlockCount(u32::from(self.blocks_per_cluster)),
                    false,
                ),
                FatSpecificInfo::Fat32(info) => (
                    if dir_cluster == ClusterId::ROOT_DIR {
                        info.first_root_dir_cluster
                    } else {
                        dir_cluster
                    },
                    None,
                    BlockCount(u32::from(self.blocks_per_cluster)),
                    false,
                ),
            };

        let mut slots = Vec::<DirectorySlot, MAX_LFN_SLOTS>::new();
        let mut preceding_lfn: Option<DirectorySlot> = None;
        let mut orphan_before_run: Option<DirectorySlot> = None;
        loop {
            let first_block = root_block.unwrap_or_else(|| self.cluster_to_block(current_cluster));
            for block_idx in first_block.range(blocks_per_step) {
                let mut found = false;
                {
                    let block = block_cache.read(block_idx).map_err(Error::DeviceError)?;
                    for (index, bytes) in block.chunks_exact(OnDiskDirEntry::LEN).enumerate() {
                        let entry = OnDiskDirEntry::new(bytes);
                        let slot = DirectorySlot {
                            block: block_idx,
                            offset: (index * OnDiskDirEntry::LEN) as u32,
                        };
                        if entry.is_valid() {
                            slots.clear();
                            orphan_before_run = None;
                            preceding_lfn = if entry.is_lfn() { Some(slot) } else { None };
                        } else {
                            if slots.is_empty() {
                                orphan_before_run = preceding_lfn;
                            }
                            let _ = slots.push(slot);
                            preceding_lfn = None;
                            if slots.len() == slots_needed {
                                found = true;
                                break;
                            }
                        }
                    }
                }
                if found {
                    // A deleted SFN may have left its final LFN slot alive.
                    // Break that old name *before* publishing a new short
                    // entry here, including across block/cluster boundaries.
                    // New LFN chains supply their own start slot instead.
                    if slots_needed == 1 {
                        if let Some(orphan) = orphan_before_run {
                            mark_one_slot_deleted(block_cache, &orphan)?;
                        }
                    }
                    return Ok(slots);
                }
            }

            if fixed_root {
                return Err(Error::NotEnoughSpace);
            }
            current_cluster = match self.next_cluster(block_cache, current_cluster) {
                Ok(next) => next,
                Err(Error::EndOfFile) => {
                    self.alloc_cluster(block_cache, Some(current_cluster), true)?
                }
                Err(error) => return Err(error),
            };
        }
    }

    /// Calls callback `func` with every valid entry in the given directory.
    /// Useful for performing directory listings.
    pub(crate) fn iterate_dir<D, F>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        mut func: F,
    ) -> Result<(), Error<D::Error>>
    where
        F: FnMut(&DirEntry) -> ControlFlow<()>,
        D: BlockDevice,
    {
        match &self.fat_specific_info {
            FatSpecificInfo::Fat16(fat16_info) => {
                self.iterate_fat16(dir_info, fat16_info, block_cache, |de, _, _| func(de))
            }
            FatSpecificInfo::Fat32(fat32_info) => {
                self.iterate_fat32(dir_info, fat32_info, block_cache, |de, _, _| func(de))
            }
        }
    }

    /// Calls callback `func` with every valid entry in the given directory, plus its ODDE.
    fn iterate_dir_internal<D, F>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        func: F,
    ) -> Result<(), Error<D::Error>>
    where
        // The flag says whether this valid slot directly follows the
        // previous valid slot, without an intervening deleted slot.
        F: FnMut(&DirEntry, &OnDiskDirEntry, bool) -> ControlFlow<()>,
        D: BlockDevice,
    {
        match &self.fat_specific_info {
            FatSpecificInfo::Fat16(fat16_info) => {
                self.iterate_fat16(dir_info, fat16_info, block_cache, func)
            }
            FatSpecificInfo::Fat32(fat32_info) => {
                self.iterate_fat32(dir_info, fat32_info, block_cache, func)
            }
        }
    }

    /// Calls callback `func` with every valid entry in the given directory,
    /// including the Long File Name.
    ///
    /// Useful for performing directory listings.
    pub(crate) fn iterate_dir_lfn<D, F>(
        &self,
        block_cache: &mut BlockCache<D>,
        lfn_buffer: &mut LfnBuffer<'_>,
        dir_info: &DirectoryInfo,
        mut func: F,
    ) -> Result<(), Error<D::Error>>
    where
        F: FnMut(&DirEntry, Option<&str>) -> ControlFlow<()>,
        D: BlockDevice,
    {
        #[derive(Clone, Copy)]
        enum SeqState {
            Waiting,
            Remaining { csum: u8, next: u8 },
            Complete { csum: u8 },
        }

        impl SeqState {
            fn update(
                self,
                lfn_buffer: &mut LfnBuffer<'_>,
                start: bool,
                sequence: u8,
                csum: u8,
                buffer: [u16; 13],
            ) -> Self {
                #[cfg(feature = "log")]
                debug!("LFN Contents {start} {sequence} {csum:02x} {buffer:04x?}");
                #[cfg(feature = "defmt-log")]
                debug!(
                    "LFN Contents {=bool} {=u8} {=u8:02x} {=[?; 13]:#04x}",
                    start, sequence, csum, buffer
                );
                match (start, sequence, self) {
                    (true, 0x01, _) => {
                        lfn_buffer.clear();
                        lfn_buffer.push(&buffer);
                        SeqState::Complete { csum }
                    }
                    // The first entry of a chain carries the highest sequence
                    // number, so this bound is what limits how long a name can
                    // be listed -- it has to reach whatever creation is willing
                    // to write.
                    (true, sequence, _) if (0x02..=MAX_LFN_ENTRIES as u8).contains(&sequence) => {
                        lfn_buffer.clear();
                        lfn_buffer.push(&buffer);
                        SeqState::Remaining {
                            csum,
                            next: sequence - 1,
                        }
                    }
                    (
                        false,
                        0x01,
                        SeqState::Remaining {
                            csum: expected,
                            next,
                        },
                    ) if next == sequence && csum == expected => {
                        lfn_buffer.push(&buffer);
                        SeqState::Complete { csum }
                    }
                    (
                        false,
                        sequence,
                        SeqState::Remaining {
                            csum: expected,
                            next,
                        },
                    ) if (0x01..MAX_LFN_ENTRIES as u8).contains(&sequence)
                        && next == sequence
                        && csum == expected =>
                    {
                        lfn_buffer.push(&buffer);
                        SeqState::Remaining {
                            csum,
                            next: sequence - 1,
                        }
                    }
                    _ => {
                        // this seems wrong
                        lfn_buffer.clear();
                        SeqState::Waiting
                    }
                }
            }
        }

        let mut seq_state = SeqState::Waiting;
        self.iterate_dir_internal(block_cache, dir_info, |de, odde, adjacent| {
            // Invalid/deleted entries aren't emitted by the iterator, but
            // they still break physical adjacency of an LFN chain.
            if !adjacent {
                seq_state = SeqState::Waiting;
                lfn_buffer.clear();
            }
            if let Some((start, this_seqno, csum, buffer)) = odde.lfn_contents() {
                seq_state = seq_state.update(lfn_buffer, start, this_seqno, csum, buffer);
                ControlFlow::Continue(())
            } else {
                let outcome = if let SeqState::Complete { csum } = seq_state {
                    if csum == de.name.csum() {
                        func(de, Some(lfn_buffer.as_str()))
                    } else {
                        func(de, None)
                    }
                } else {
                    func(de, None)
                };
                // A completed LFN belongs only to the immediately following
                // short entry, never to another entry with the same checksum.
                seq_state = SeqState::Waiting;
                lfn_buffer.clear();
                outcome
            }
        })
    }

    /// Calls callback `func` with every valid entry in the given FAT16 directory.
    ///
    /// Useful for performing directory listings.
    fn iterate_fat16<D, F>(
        &self,
        dir_info: &DirectoryInfo,
        fat16_info: &Fat16Info,
        block_cache: &mut BlockCache<D>,
        mut func: F,
    ) -> Result<(), Error<D::Error>>
    where
        F: for<'odde> FnMut(&DirEntry, &OnDiskDirEntry<'odde>, bool) -> ControlFlow<()>,
        D: BlockDevice,
    {
        // Root directories on FAT16 have a fixed size, because they use
        // a specially reserved space on disk (see
        // `first_root_dir_block`). Other directories can have any size
        // as they are made of regular clusters.
        let mut current_cluster = Some(dir_info.cluster);
        let mut previous_valid = false;
        let mut first_dir_block_num = match dir_info.cluster {
            ClusterId::ROOT_DIR => self.lba_start + fat16_info.first_root_dir_block,
            _ => self.cluster_to_block(dir_info.cluster),
        };
        let dir_size = match dir_info.cluster {
            ClusterId::ROOT_DIR => {
                let len_bytes = u32::from(fat16_info.root_entries_count) * OnDiskDirEntry::LEN_U32;
                BlockCount::from_bytes(len_bytes)
            }
            _ => BlockCount(u32::from(self.blocks_per_cluster)),
        };

        'outer: while let Some(cluster) = current_cluster {
            for block_idx in first_dir_block_num.range(dir_size) {
                trace!("Reading FAT");
                let block = block_cache.read(block_idx)?;
                for (i, dir_entry_bytes) in block.chunks_exact(OnDiskDirEntry::LEN).enumerate() {
                    let dir_entry = OnDiskDirEntry::new(dir_entry_bytes);
                    if dir_entry.is_end() {
                        // Can quit early
                        break 'outer;
                    } else if dir_entry.is_valid() {
                        // Safe, since Block::LEN always fits on a u32
                        let start = (i * OnDiskDirEntry::LEN) as u32;
                        let entry = dir_entry.get_entry(FatType::Fat16, block_idx, start);
                        let adjacent = previous_valid;
                        previous_valid = true;
                        if func(&entry, &dir_entry, adjacent) == ControlFlow::Break(()) {
                            break 'outer;
                        }
                    } else {
                        previous_valid = false;
                    }
                }
            }
            if cluster != ClusterId::ROOT_DIR {
                current_cluster = match self.next_cluster(block_cache, cluster) {
                    Ok(n) => {
                        first_dir_block_num = self.cluster_to_block(n);
                        Some(n)
                    }
                    // The chain ending is what "no more entries" means; a
                    // chain we could not follow is not the same answer, and
                    // callers that treat NotFound as proof of absence need
                    // to be able to tell those apart.
                    Err(Error::EndOfFile) => None,
                    Err(error) => return Err(error),
                };
            } else {
                current_cluster = None;
            }
        }
        Ok(())
    }

    /// Calls callback `func` with every valid entry in the given FAT32 directory.
    ///
    /// Useful for performing directory listings.
    fn iterate_fat32<D, F>(
        &self,
        dir_info: &DirectoryInfo,
        fat32_info: &Fat32Info,
        block_cache: &mut BlockCache<D>,
        mut func: F,
    ) -> Result<(), Error<D::Error>>
    where
        F: for<'odde> FnMut(&DirEntry, &OnDiskDirEntry<'odde>, bool) -> ControlFlow<()>,
        D: BlockDevice,
    {
        // All directories on FAT32 have a cluster chain but the root
        // dir starts in a specified cluster.
        let mut current_cluster = match dir_info.cluster {
            ClusterId::ROOT_DIR => Some(fat32_info.first_root_dir_cluster),
            _ => Some(dir_info.cluster),
        };
        let mut previous_valid = false;
        'outer: while let Some(cluster) = current_cluster {
            let start_block_idx = self.cluster_to_block(cluster);
            for block_idx in start_block_idx.range(BlockCount(u32::from(self.blocks_per_cluster))) {
                trace!("Reading FAT");
                let block = block_cache.read(block_idx).map_err(Error::DeviceError)?;
                for (i, dir_entry_bytes) in block.chunks_exact(OnDiskDirEntry::LEN).enumerate() {
                    let dir_entry = OnDiskDirEntry::new(dir_entry_bytes);
                    if dir_entry.is_end() {
                        // Can quit early
                        break 'outer;
                    } else if dir_entry.is_valid() {
                        // Safe, since Block::LEN always fits on a u32
                        let start = (i * OnDiskDirEntry::LEN) as u32;
                        let entry = dir_entry.get_entry(FatType::Fat32, block_idx, start);
                        let adjacent = previous_valid;
                        previous_valid = true;
                        if let ControlFlow::Break(_) = func(&entry, &dir_entry, adjacent) {
                            // Can quit early
                            break 'outer;
                        }
                    } else {
                        previous_valid = false;
                    }
                }
            }
            current_cluster = match self.next_cluster(block_cache, cluster) {
                Ok(n) => Some(n),
                Err(Error::EndOfFile) => None,
                Err(error) => return Err(error),
            };
        }
        Ok(())
    }

    /// Get an entry from the given directory
    pub(crate) fn find_directory_entry<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        match_name: &ShortFileName,
    ) -> Result<DirEntry, Error<D::Error>>
    where
        D: BlockDevice,
    {
        let mut result = Err(Error::NotFound);
        self.iterate_dir(block_cache, dir_info, |de| {
            if de.name == *match_name {
                result = Ok(de.clone());
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })?;
        result
    }

    /// Get an entry from the given directory
    pub(crate) fn find_directory_entry_by_lfn<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        match_name: &str,
    ) -> Result<DirEntry, Error<D::Error>>
    where
        D: BlockDevice,
    {
        self.find_directory_entry_by_lfn_inner(block_cache, dir_info, match_name, false)
    }

    /// Work out the 8.3 alias a long name will be filed under.
    ///
    /// Every FAT entry has a short name whether or not it has a long one, and
    /// a reader that predates long names sees only the short one. It is not
    /// part of what the caller asked for, so the caller does not supply it: it
    /// has to be unique within the directory, and the directory is the only
    /// thing that can decide that.
    ///
    /// The alias is derived from the long name so it stays recognisable --
    /// upper-cased, spaces and interior dots removed, anything outside ASCII
    /// or outside what 8.3 permits replaced with `_` -- and then given a `~1`
    /// to `~4` tail until nothing in the directory answers to it. The base is
    /// shortened to make room, so `A Real Book.epub` becomes `AREALB~1.EPU`.
    ///
    /// Past `~4` readability stops being worth the search, and the tail
    /// becomes two characters of base followed by four hex digits of a digest
    /// of the long name. That is 65536 candidates rather than the 999 a
    /// decimal tail allows, and it almost always settles on the first, which
    /// matters for a directory expected to hold thousands of files whose names
    /// share an opening.
    ///
    /// Gives up with [`Error::FileAlreadyExists`] only once that space is
    /// exhausted too.
    pub(crate) fn generate_short_alias<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        long_name: &str,
    ) -> Result<ShortFileName, Error<D::Error>>
    where
        D: BlockDevice,
    {
        let (base, ext) = short_name_basis(long_name);

        // The readable forms first, so an alias glanced at on a computer still
        // resembles the file it belongs to.
        for tail in 1..=4u32 {
            let candidate = compose_alias(&base, &ext, tail);
            if let Some(sfn) = self.claim_alias(block_cache, dir_info, &candidate)? {
                return Ok(sfn);
            }
        }

        // Then spread out. Starting from the name's own digest means two
        // different names rarely probe the same candidate first.
        let digest = long_name_digest(long_name);
        for probe in 0..=u16::MAX {
            let candidate = compose_hashed_alias(&base, &ext, digest.wrapping_add(probe));
            if let Some(sfn) = self.claim_alias(block_cache, dir_info, &candidate)? {
                return Ok(sfn);
            }
        }
        Err(Error::FileAlreadyExists)
    }

    /// Take `candidate` as an alias if the directory has nothing by that name.
    fn claim_alias<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        candidate: &str,
    ) -> Result<Option<ShortFileName>, Error<D::Error>>
    where
        D: BlockDevice,
    {
        // Built from ASCII by construction, so a parse failure would be a bug
        // here rather than anything the caller did.
        let Ok(sfn) = ShortFileName::create_from_str(candidate) else {
            return Err(Error::FilenameError(FilenameError::InvalidCharacter));
        };
        if self.name_is_taken(block_cache, dir_info, candidate)? {
            return Ok(None);
        }
        Ok(Some(sfn))
    }

    /// Is `name` already taken in this directory?
    ///
    /// FAT gives a directory one namespace, not two: an entry's long name and
    /// its short name both live in it, and names that differ only by case are
    /// the same name. Every name a new entry will answer to has to be checked
    /// against both halves of it -- the long name *and* the short alias, since
    /// an alias can equally well collide with some existing entry's long name.
    /// Otherwise a directory ends up with two entries answering to one name,
    /// and a lookup resolves to whichever comes first on disk.
    pub(crate) fn name_is_taken<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        name: &str,
    ) -> Result<bool, Error<D::Error>>
    where
        D: BlockDevice,
    {
        // Against existing long names, ignoring case.
        match self.find_directory_entry_by_lfn_inner(block_cache, dir_info, name, true) {
            Ok(_) => return Ok(true),
            Err(Error::NotFound) => {}
            Err(error) => return Err(error),
        }

        // Against existing short names. Only a name that is itself 8.3-shaped
        // can collide with one, and ShortFileName comparison is already
        // case-insensitive because it stores the upper-cased form.
        if let Ok(as_short) = ShortFileName::create_from_str(name) {
            match self.find_directory_entry(block_cache, dir_info, &as_short) {
                Ok(_) => return Ok(true),
                Err(Error::NotFound) => {}
                Err(error) => return Err(error),
            }
        }

        Ok(false)
    }

    /// [`Self::name_is_taken`] for a set of 8.3 names in one walk. Sets
    /// `taken[i]` when the directory answers to `names[i]` by a short name
    /// or, ignoring case, by a long name. Leaves the other flags alone.
    ///
    /// A long name that spells an 8.3 name has at most twelve characters,
    /// all in the Basic Multilingual Plane, so it is a single long-name
    /// entry. Longer chains are skipped without being read.
    pub(crate) fn names_taken<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        names: &[ShortFileName],
        taken: &mut [bool],
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        // The one-entry long name just seen, waiting for its short entry.
        let mut long: Option<(u8, [u16; LFN_CHARS_PER_ENTRY])> = None;
        self.iterate_dir_internal(block_cache, dir_info, |de, odde, adjacent| {
            // A deleted slot breaks the LFN's physical adjacency to its
            // owner. The next valid SFN must not inherit that orphaned name.
            if !adjacent {
                long = None;
            }
            // Every valid entry, as `find_directory_entry` compares them.
            for (name, flag) in names.iter().zip(taken.iter_mut()) {
                if de.name == *name {
                    *flag = true;
                }
            }
            match odde.lfn_contents() {
                Some((true, 1, csum, words)) => long = Some((csum, words)),
                Some(_) => long = None,
                None => {
                    if let Some((csum, words)) = long.take() {
                        if de.name.csum() == csum {
                            for (name, flag) in names.iter().zip(taken.iter_mut()) {
                                if !*flag && long_name_spells(&words, name) {
                                    *flag = true;
                                }
                            }
                        }
                    }
                }
            }
            ControlFlow::Continue(())
        })
    }

    fn find_directory_entry_by_lfn_inner<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        match_name: &str,
        fold_case: bool,
    ) -> Result<DirEntry, Error<D::Error>>
    where
        D: BlockDevice,
    {
        let mut result = Err(Error::NotFound);
        enum SeqState<'a> {
            /// Looking for the first entry in an LFN sequence
            Waiting,
            /// Scanning through an LFN sequence
            Scanning {
                remaining: &'a str,
                sequence: u8,
                csum: u8,
            },
            /// Found an entry we like
            Found { csum: u8 },
        }

        let mut state = SeqState::Waiting;
        // Half of a surrogate pair that straddles the boundary between two
        // entries, waiting for the half that completes it.
        let mut pending_low: Option<u16> = None;
        self.iterate_dir_internal(block_cache, dir_info, |de, odde, adjacent| {
            // Start entries can begin a new sequence even if the previous
            // sequence was incomplete. Deleted slots also break adjacency.
            if !adjacent || odde.lfn_contents().is_some_and(|(start, _, _, _)| start) {
                state = SeqState::Waiting;
                pending_low = None;
            }
            match state {
                SeqState::Waiting => {
                    debug!("Am waiting for LFN start");
                    let mut remaining = match_name;
                    if let Some((true, sequence, csum, buffer)) = odde.lfn_contents() {
                        // A malformed start with sequence zero would underflow
                        // at sequence - 1 in debug builds; oversized chains
                        // cannot describe a valid VFAT name either.
                        if !(1..=MAX_LFN_ENTRIES as u8).contains(&sequence) {
                            return ControlFlow::Continue(());
                        }
                        #[cfg(feature = "defmt-log")]
                        debug!("{:02x} {:02x} {:04x}", sequence, csum, buffer);
                        #[cfg(feature = "log")]
                        debug!("{:02x} {:02x} {:04x?}", sequence, csum, buffer);
                        // trim padding and NUL words off the end of the file name (which is the part that comes first)
                        pending_low = None;
                        if !strip_lfn_words(
                            buffer
                                .iter()
                                .rev()
                                .skip_while(|b| **b == 0xFFFF)
                                .skip_while(|b| **b == 0x0000)
                                .copied(),
                            &mut remaining,
                            &mut pending_low,
                            fold_case,
                        ) {
                            debug!("No, didn't want that");
                            state = SeqState::Waiting;
                            pending_low = None;
                            return ControlFlow::Continue(());
                        }
                        if sequence == 1 {
                            // last piece
                            if remaining.is_empty() {
                                // found it
                                state = SeqState::Found { csum }
                            } else {
                                // no, we have characters left over
                                state = SeqState::Waiting
                            }
                        } else {
                            // keep looking
                            state = SeqState::Scanning {
                                remaining,
                                sequence: sequence - 1,
                                csum,
                            };
                        }
                    }
                }
                SeqState::Scanning {
                    remaining,
                    sequence,
                    csum,
                } => {
                    debug!(
                        "Am waiting for more LFN sequence={:02x}, csum={:02x}",
                        sequence, csum
                    );
                    let mut remaining = remaining;
                    if let Some((false, this_sequence, this_csum, buffer)) = odde.lfn_contents() {
                        #[cfg(feature = "defmt-log")]
                        debug!("{:02x} {:02x} {:04x}", sequence, csum, buffer);
                        #[cfg(feature = "log")]
                        debug!("{:02x} {:02x} {:04x?}", sequence, csum, buffer);
                        if (this_sequence != sequence) || (this_csum != csum) {
                            // not what we wanted
                            debug!(
                                "No! Got sequence={:02x}, csum={:02x}",
                                this_sequence, this_csum
                            );
                            state = SeqState::Waiting;
                            pending_low = None;
                            return ControlFlow::Continue(());
                        }
                        if !strip_lfn_words(
                            buffer.iter().rev().copied(),
                            &mut remaining,
                            &mut pending_low,
                            fold_case,
                        ) {
                            debug!("No, didn't want that");
                            state = SeqState::Waiting;
                            pending_low = None;
                            return ControlFlow::Continue(());
                        }
                        if sequence == 1 {
                            // last piece
                            if remaining.is_empty() {
                                // found it
                                state = SeqState::Found { csum }
                            } else {
                                // no, we have characters left over
                                state = SeqState::Waiting
                            }
                        } else {
                            // keep looking
                            state = SeqState::Scanning {
                                remaining,
                                sequence: sequence - 1,
                                csum,
                            };
                        }
                    } else {
                        // A non-continuation entry cannot belong to the LFN
                        // we were scanning.
                        state = SeqState::Waiting;
                        pending_low = None;
                    }
                }
                SeqState::Found { csum } => {
                    // Only the very next valid short entry can own this LFN.
                    if !de.attributes.is_lfn() {
                        let calc_csum = de.name.csum();
                        if calc_csum == csum {
                            result = Ok(de.clone());
                            return ControlFlow::Break(());
                        } else {
                            debug!("Bad csum {:02x} != {:02x}", calc_csum, csum);
                        }
                    }
                    state = SeqState::Waiting;
                    pending_low = None;
                }
            }
            ControlFlow::Continue(())
        })?;
        result
    }

    /// Delete an entry from the given directory
    pub(crate) fn delete_directory_entry<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        match_name: &ShortFileName,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        let slots = self.find_directory_entry_slots(block_cache, dir_info, match_name)?;
        mark_directory_slots_deleted(block_cache, &slots)
    }

    /// Unlink each `Some` entry in `entries`, found by the block and offset
    /// it records, with its long-name slots, in one walk and one write per
    /// block touched.
    ///
    /// As in [`mark_directory_slots_deleted`], the short entry is the commit
    /// point: long-name slots in an earlier block are marked only after the
    /// block holding the short entry is written. [`Error::NotFound`] if the
    /// walk ends with an entry not reached.
    pub(crate) fn unlink_directory_entries<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        entries: &[Option<DirEntry>],
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        let mut left = entries.iter().flatten().count();
        if left == 0 {
            return Ok(());
        }
        let (mut current_cluster, root_block, blocks_per_step, fixed_root) =
            self.directory_walk_start(dir_info.cluster);
        let mut pending = PendingLfnSlots::new();
        loop {
            let first_block = root_block.unwrap_or_else(|| self.cluster_to_block(current_cluster));
            for block_idx in first_block.range(blocks_per_step) {
                let mut dirty = false;
                for index in 0..Block::LEN / OnDiskDirEntry::LEN {
                    let start = index * OnDiskDirEntry::LEN;
                    let block = block_cache
                        .read_mut(block_idx)
                        .map_err(Error::DeviceError)?;
                    let entry = OnDiskDirEntry::new(&block[start..start + OnDiskDirEntry::LEN]);
                    if entry.is_end() {
                        if dirty {
                            block_cache.write_back().map_err(Error::DeviceError)?;
                        }
                        return Err(Error::NotFound);
                    }
                    if !entry.is_valid() {
                        pending.clear();
                        continue;
                    }
                    let slot = DirectorySlot {
                        block: block_idx,
                        offset: start as u32,
                    };
                    if entry.is_lfn() {
                        pending.observe(&entry, slot);
                        continue;
                    }
                    let hit = entries.iter().flatten().find(|e| {
                        e.entry_block == block_idx
                            && e.entry_offset == slot.offset
                            && entry.matches(&e.name)
                    });
                    let Some(hit) = hit else {
                        pending.clear();
                        continue;
                    };
                    let owns_long_name = pending.belongs_to(&hit.name);
                    block[start] = 0xE5;
                    dirty = true;
                    let mut earlier = false;
                    if owns_long_name {
                        for lfn in pending.slots.iter() {
                            if lfn.block == block_idx {
                                block[lfn.offset as usize] = 0xE5;
                            } else {
                                earlier = true;
                            }
                        }
                    }
                    if earlier {
                        // Commit the short entry before tidying the block
                        // before it, as a single unlink does.
                        block_cache.write_back().map_err(Error::DeviceError)?;
                        dirty = false;
                        for lfn in pending.slots.iter().filter(|s| s.block != block_idx) {
                            if mark_one_slot_deleted(block_cache, lfn).is_err() {
                                break;
                            }
                        }
                    }
                    pending.clear();
                    left -= 1;
                    if left == 0 {
                        if dirty {
                            block_cache.write_back().map_err(Error::DeviceError)?;
                        }
                        return Ok(());
                    }
                }
                if dirty {
                    block_cache.write_back().map_err(Error::DeviceError)?;
                }
            }
            if fixed_root {
                return Err(Error::NotFound);
            }
            current_cluster = match self.next_cluster(block_cache, current_cluster) {
                Ok(next) => next,
                Err(Error::EndOfFile) => return Err(Error::NotFound),
                Err(error) => return Err(error),
            };
        }
    }

    fn find_directory_entry_slots<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        dir_info: &DirectoryInfo,
        match_name: &ShortFileName,
    ) -> Result<Vec<DirectorySlot, MAX_LFN_SLOTS>, Error<D::Error>>
    where
        D: BlockDevice,
    {
        let (mut current_cluster, root_block, blocks_per_step, fixed_root) =
            match &self.fat_specific_info {
                FatSpecificInfo::Fat16(info) if dir_info.cluster == ClusterId::ROOT_DIR => {
                    let bytes = u32::from(info.root_entries_count) * OnDiskDirEntry::LEN_U32;
                    (
                        ClusterId::ROOT_DIR,
                        Some(self.lba_start + info.first_root_dir_block),
                        BlockCount::from_bytes(bytes),
                        true,
                    )
                }
                FatSpecificInfo::Fat16(_) => (
                    dir_info.cluster,
                    None,
                    BlockCount(u32::from(self.blocks_per_cluster)),
                    false,
                ),
                FatSpecificInfo::Fat32(info) => (
                    if dir_info.cluster == ClusterId::ROOT_DIR {
                        info.first_root_dir_cluster
                    } else {
                        dir_info.cluster
                    },
                    None,
                    BlockCount(u32::from(self.blocks_per_cluster)),
                    false,
                ),
            };

        let mut pending = PendingLfnSlots::new();
        loop {
            let first_block = root_block.unwrap_or_else(|| self.cluster_to_block(current_cluster));
            for block_idx in first_block.range(blocks_per_step) {
                let block = block_cache.read(block_idx).map_err(Error::DeviceError)?;
                for (index, bytes) in block.chunks_exact(OnDiskDirEntry::LEN).enumerate() {
                    let entry = OnDiskDirEntry::new(bytes);
                    if entry.is_end() {
                        return Err(Error::NotFound);
                    }
                    if !entry.is_valid() {
                        pending.clear();
                        continue;
                    }
                    let slot = DirectorySlot {
                        block: block_idx,
                        offset: (index * OnDiskDirEntry::LEN) as u32,
                    };
                    if entry.is_lfn() {
                        pending.observe(&entry, slot);
                        continue;
                    }
                    if entry.matches(match_name) {
                        let mut slots = Vec::<DirectorySlot, MAX_LFN_SLOTS>::new();
                        if pending.belongs_to(match_name) {
                            for lfn_slot in pending.slots.iter().copied() {
                                let _ = slots.push(lfn_slot);
                            }
                        }
                        let _ = slots.push(slot);
                        return Ok(slots);
                    }
                    pending.clear();
                }
            }

            if fixed_root {
                return Err(Error::NotFound);
            }
            current_cluster = match self.next_cluster(block_cache, current_cluster) {
                Ok(next) => next,
                Err(Error::EndOfFile) => return Err(Error::NotFound),
                Err(error) => return Err(error),
            };
        }
    }

    /// Finds the next free cluster after the start_cluster and before end_cluster
    ///
    /// Replacing a file frees clusters below the hint, so this passes over what
    /// is known to be full, or each search would read past the same files.
    pub(crate) fn find_next_free_cluster<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        start_cluster: ClusterId,
        end_cluster: ClusterId,
    ) -> Result<ClusterId, Error<D::Error>>
    where
        D: BlockDevice,
    {
        let found = self.search_free_cluster(block_cache, start_cluster, end_cluster);
        match &found {
            Ok(cluster) => self.note_full(start_cluster.0..cluster.0),
            Err(Error::NotEnoughSpace) => self.note_full(start_cluster.0..end_cluster.0),
            Err(_) => {}
        }
        found
    }

    fn search_free_cluster<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        start_cluster: ClusterId,
        end_cluster: ClusterId,
    ) -> Result<ClusterId, Error<D::Error>>
    where
        D: BlockDevice,
    {
        let mut current_cluster = start_cluster;
        match &self.fat_specific_info {
            FatSpecificInfo::Fat16(_fat16_info) => {
                while current_cluster.0 < end_cluster.0 {
                    if let Some(end) = self.known_full_until(current_cluster) {
                        current_cluster = end;
                        continue;
                    }
                    trace!(
                        "current_cluster={:?}, end_cluster={:?}",
                        current_cluster, end_cluster
                    );
                    let fat_offset = current_cluster.0 * 2;
                    trace!("fat_offset = {:?}", fat_offset);
                    let this_fat_block_num =
                        self.lba_start + self.fat_start.offset_bytes(fat_offset);
                    trace!("this_fat_block_num = {:?}", this_fat_block_num);
                    let mut this_fat_ent_offset = usize::try_from(fat_offset % Block::LEN_U32)
                        .map_err(|_| Error::ConversionError)?;
                    trace!("Reading block {:?}", this_fat_block_num);
                    let block = block_cache
                        .read(this_fat_block_num)
                        .map_err(Error::DeviceError)?;
                    while this_fat_ent_offset <= Block::LEN - 2 && current_cluster.0 < end_cluster.0
                    {
                        let fat_entry = LittleEndian::read_u16(
                            &block[this_fat_ent_offset..=this_fat_ent_offset + 1],
                        );
                        if fat_entry == 0 {
                            return Ok(current_cluster);
                        }
                        this_fat_ent_offset += 2;
                        current_cluster += 1;
                    }
                }
            }
            FatSpecificInfo::Fat32(_fat32_info) => {
                while current_cluster.0 < end_cluster.0 {
                    if let Some(end) = self.known_full_until(current_cluster) {
                        current_cluster = end;
                        continue;
                    }
                    trace!(
                        "current_cluster={:?}, end_cluster={:?}",
                        current_cluster, end_cluster
                    );
                    let fat_offset = current_cluster.0 * 4;
                    trace!("fat_offset = {:?}", fat_offset);
                    let this_fat_block_num =
                        self.lba_start + self.fat_start.offset_bytes(fat_offset);
                    trace!("this_fat_block_num = {:?}", this_fat_block_num);
                    let mut this_fat_ent_offset = usize::try_from(fat_offset % Block::LEN_U32)
                        .map_err(|_| Error::ConversionError)?;
                    trace!("Reading block {:?}", this_fat_block_num);
                    let block = block_cache
                        .read(this_fat_block_num)
                        .map_err(Error::DeviceError)?;
                    while this_fat_ent_offset <= Block::LEN - 4 && current_cluster.0 < end_cluster.0
                    {
                        let fat_entry = LittleEndian::read_u32(
                            &block[this_fat_ent_offset..=this_fat_ent_offset + 3],
                        ) & 0x0FFF_FFFF;
                        if fat_entry == 0 {
                            return Ok(current_cluster);
                        }
                        this_fat_ent_offset += 4;
                        current_cluster += 1;
                    }
                }
            }
        }
        warn!("Out of space...");
        Err(Error::NotEnoughSpace)
    }

    /// Tries to allocate a cluster
    pub(crate) fn alloc_cluster<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        prev_cluster: Option<ClusterId>,
        zero: bool,
    ) -> Result<ClusterId, Error<D::Error>>
    where
        D: BlockDevice,
    {
        debug!("Allocating new cluster, prev_cluster={:?}", prev_cluster);
        let end_cluster = ClusterId(self.cluster_count + RESERVED_ENTRIES);
        let start_cluster = match self.next_free_cluster {
            Some(cluster) if cluster.0 < end_cluster.0 => cluster,
            _ => ClusterId(RESERVED_ENTRIES),
        };
        trace!(
            "Finding next free between {:?}..={:?}",
            start_cluster, end_cluster
        );
        let new_cluster = match self.find_next_free_cluster(block_cache, start_cluster, end_cluster)
        {
            Ok(cluster) => cluster,
            // Only "nothing free above the hint" is a reason to wrap around and
            // look below it. A read that failed has not searched that range, so
            // wrapping on it would let a working lower range hide the failure
            // completely.
            Err(Error::NotEnoughSpace) if start_cluster.0 > RESERVED_ENTRIES => {
                debug!(
                    "Retrying, finding next free between {:?}..={:?}",
                    ClusterId(RESERVED_ENTRIES),
                    end_cluster
                );
                self.find_next_free_cluster(block_cache, ClusterId(RESERVED_ENTRIES), end_cluster)?
            }
            Err(e) => return Err(e),
        };
        // This new cluster is the end of the file's chain
        self.update_fat(block_cache, new_cluster, ClusterId::END_OF_FILE)?;
        self.fsinfo_dirty = true;
        // If there's something before this new one, update the FAT to point it at us
        if let Some(cluster) = prev_cluster {
            trace!(
                "Updating old cluster {:?} to {:?} in FAT",
                cluster, new_cluster
            );
            self.update_fat(block_cache, cluster, new_cluster)?;
        }
        trace!(
            "Finding next free between {:?}..={:?}",
            new_cluster, end_cluster
        );
        // The cluster is now claimed in the FAT and linked to its predecessor,
        // so the allocation has happened whatever follows. What is left is
        // finding where the *next* search should start, which is a hint and
        // nothing more.
        //
        // Failing that search must not turn a completed allocation into an
        // error. Claiming the last free cluster on the volume makes it fail
        // every time -- there is genuinely nothing after it -- and reporting
        // that would strand the cluster we just linked: callers allocating a
        // file's first cluster never get to record it in the directory entry,
        // and a directory being extended would keep a cluster that the zeroing
        // below never reached, leaving whatever used to be there readable as
        // directory entries.
        //
        // So the hint is best-effort. `None` means "start from the beginning
        // next time", which is always safe, just slower. A device error here
        // is dropped rather than reported, because the operation the caller
        // asked for did succeed; anything genuinely wrong with the card will
        // resurface on the next read or write that depends on it.
        self.next_free_cluster =
            match self.find_next_free_cluster(block_cache, new_cluster, end_cluster) {
                Ok(cluster) => Some(cluster),
                Err(_) if new_cluster.0 > RESERVED_ENTRIES => self
                    .find_next_free_cluster(block_cache, ClusterId(RESERVED_ENTRIES), end_cluster)
                    .ok(),
                Err(_) => None,
            };
        debug!("Next free cluster is {:?}", self.next_free_cluster);
        // Record that we've allocated a cluster. The count can already read
        // zero with a cluster free: it is kept pessimistic on purpose where a
        // write it depends on may not have landed, and the scan above, not
        // the count, is what decides there is space. So it stops at zero.
        if let Some(ref mut number_free_cluster) = self.free_clusters_count {
            *number_free_cluster = number_free_cluster.saturating_sub(1);
        };
        if zero {
            let start_block_idx = self.cluster_to_block(new_cluster);
            let num_blocks = BlockCount(u32::from(self.blocks_per_cluster));
            for block_idx in start_block_idx.range(num_blocks) {
                trace!("Zeroing cluster {:?}", block_idx);
                let _block = block_cache.blank_mut(block_idx);
                block_cache.write_back()?;
            }
        }
        debug!("All done, returning {:?}", new_cluster);
        Ok(new_cluster)
    }

    /// Whether this identifies a data cluster on this volume.
    ///
    /// The first two entries are the media descriptor and the end-of-chain
    /// marker rather than clusters, and anything at or past
    /// `cluster_count + RESERVED_ENTRIES` does not exist. Neither has a FAT
    /// entry inside the region the FAT covers, so following or freeing one
    /// reads or writes something else.
    pub(crate) fn is_data_cluster(&self, cluster: ClusterId) -> bool {
        cluster.0 >= RESERVED_ENTRIES && cluster.0 < self.cluster_count + RESERVED_ENTRIES
    }

    /// Whether this cluster's FAT entry says free.
    ///
    /// Reads the entry rather than inferring from [`Self::next_cluster`],
    /// whose answer for a free entry differs between FAT16 and FAT32 (one
    /// returns cluster zero, the other an unterminated-chain error).
    pub(crate) fn cluster_is_free<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        cluster: ClusterId,
    ) -> Result<bool, Error<D::Error>>
    where
        D: BlockDevice,
    {
        match &self.fat_specific_info {
            FatSpecificInfo::Fat16(_) => {
                let fat_offset = cluster.0 * 2;
                let this_fat_block_num = self.lba_start + self.fat_start.offset_bytes(fat_offset);
                let this_fat_ent_offset = (fat_offset % Block::LEN_U32) as usize;
                let block = block_cache.read(this_fat_block_num)?;
                let entry =
                    LittleEndian::read_u16(&block[this_fat_ent_offset..=this_fat_ent_offset + 1]);
                Ok(entry == 0x0000)
            }
            FatSpecificInfo::Fat32(_) => {
                let fat_offset = cluster.0 * 4;
                let this_fat_block_num = self.lba_start + self.fat_start.offset_bytes(fat_offset);
                let this_fat_ent_offset = (fat_offset % Block::LEN_U32) as usize;
                let block = block_cache.read(this_fat_block_num)?;
                let entry =
                    LittleEndian::read_u32(&block[this_fat_ent_offset..=this_fat_ent_offset + 3])
                        & 0x0FFF_FFFF;
                Ok(entry == 0x0000_0000)
            }
        }
    }

    /// Marks one cluster free, whether or not it already was.
    ///
    /// Returns whether the entry changed, so the free-cluster bookkeeping is
    /// adjusted once per cluster actually freed rather than once per call.
    ///
    /// Unlike [`Self::truncate_cluster_chain`] this follows no links: the
    /// caller names the cluster. That is what makes it replayable. A reclaim
    /// interrupted part way has already destroyed the links that would find
    /// the rest of its chain, so the only way to finish one is to have
    /// recorded the cluster numbers before freeing began -- and then a replay
    /// necessarily re-frees clusters the previous attempt got to.
    pub(crate) fn free_one_cluster<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        cluster: ClusterId,
    ) -> Result<bool, Error<D::Error>>
    where
        D: BlockDevice,
    {
        // Writing a reserved entry would corrupt the FAT for every file on
        // the volume; writing past the end would corrupt whatever lives
        // there instead.
        if !self.is_data_cluster(cluster) {
            return Err(Error::BadCluster);
        }
        // The read decides only whether the free-space accounting should
        // move. The write happens either way, including when this entry
        // already reads free.
        //
        // That is not a wasted write on a replay. `update_fat` mirrors the
        // entry into the second FAT with a separate device write, so a reset
        // between the two leaves the copies disagreeing -- and it leaves the
        // primary, which is the one this read consults, already saying free.
        // Skipping the write then would declare the cluster reclaimed and
        // leave the second FAT holding the old chain link for good. A replay
        // that cannot repair the half of the mutation it is most likely to
        // have interrupted is not a replay.
        let was_free = self.cluster_is_free(block_cache, cluster)?;
        self.update_fat(block_cache, cluster, ClusterId::EMPTY)?;
        if was_free {
            return Ok(false);
        }
        self.fsinfo_dirty = true;
        if let Some(ref mut next_free_cluster) = self.next_free_cluster {
            if next_free_cluster.0 > cluster.0 {
                *next_free_cluster = cluster;
            }
        } else {
            self.next_free_cluster = Some(cluster);
        }
        if let Some(count) = self.free_clusters_count {
            self.free_clusters_count = count.checked_add(1).filter(|n| *n <= self.cluster_count);
        }
        Ok(true)
    }

    /// A valid beginning for a directory entry's chain, including an empty file.
    pub(crate) fn is_chain_start(&self, cluster: ClusterId) -> bool {
        cluster.0 < RESERVED_ENTRIES || self.is_data_cluster(cluster)
    }

    /// Free a chain for ordinary deletion. Not safe to resume after a power
    /// cut: journaled reclamation instead records every cluster in advance
    /// and uses [`Self::free_one_cluster`] on replay.
    pub(crate) fn free_cluster_chain<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        first: ClusterId,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        self.free_cluster_chain_avoiding(block_cache, first, None)
    }

    /// Free a detached tail without ever freeing a cluster retained by the
    /// directory entry. A cyclic tail can lead back to the head even after
    /// its FAT entry has been cut to EOF.
    fn free_cluster_chain_avoiding<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        first: ClusterId,
        retained: Option<ClusterId>,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        if first.0 < RESERVED_ENTRIES {
            return Ok(());
        }
        if !self.is_data_cluster(first) {
            return Err(Error::BadCluster);
        }
        let mut at = first;
        // Corrupt cyclic FAT chains must not hang the device indefinitely.
        for _ in 0..self.cluster_count {
            if Some(at) == retained {
                return Err(Error::UnterminatedFatChain);
            }
            let next = match self.next_cluster(block_cache, at) {
                Ok(cluster) if self.is_data_cluster(cluster) => Some(cluster),
                Ok(_) => return Err(Error::BadCluster),
                Err(Error::EndOfFile) => None,
                Err(error) => return Err(error),
            };
            self.free_one_cluster(block_cache, at)?;
            match next {
                Some(cluster) => at = cluster,
                None => return Ok(()),
            }
        }
        Err(Error::UnterminatedFatChain)
    }

    /// Inspect the first link without modifying the file. Truncation must
    /// reject an invalid head or first successor before persisting a new
    /// length; the rest of the chain is checked during reclamation.
    pub(crate) fn truncation_tail<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        head: ClusterId,
    ) -> Result<Option<ClusterId>, Error<D::Error>>
    where
        D: BlockDevice,
    {
        if head.0 < RESERVED_ENTRIES {
            return Ok(None);
        }
        if !self.is_data_cluster(head) {
            return Err(Error::BadCluster);
        }
        match self.next_cluster(block_cache, head) {
            Ok(next) if self.is_data_cluster(next) && next != head => Ok(Some(next)),
            Ok(_) => Err(Error::BadCluster),
            Err(Error::EndOfFile) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The directory entry already records a zero length before this call:
    /// if a FAT update fails, no live file advertises the detached tail.
    /// Never free the retained head, even when a corrupt tail links back to it.
    pub(crate) fn truncate_cluster_chain<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        head: ClusterId,
        tail: Option<ClusterId>,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        if let Some(tail) = tail {
            self.update_fat(block_cache, head, ClusterId::END_OF_FILE)?;
            self.free_cluster_chain_avoiding(block_cache, tail, Some(head))?;
        }
        Ok(())
    }

    /// Writes a Directory Entry to the disk
    pub(crate) fn write_entry_to_disk<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        entry: &DirEntry,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        let fat_type = match self.fat_specific_info {
            FatSpecificInfo::Fat16(_) => FatType::Fat16,
            FatSpecificInfo::Fat32(_) => FatType::Fat32,
        };
        trace!("Reading directory for update");
        let block = block_cache
            .read_mut(entry.entry_block)
            .map_err(Error::DeviceError)?;

        let start = usize::try_from(entry.entry_offset).map_err(|_| Error::ConversionError)?;
        block[start..start + 32].copy_from_slice(&entry.serialize(fat_type)[..]);

        trace!("Updating directory");
        block_cache.write_back().map_err(Error::DeviceError)?;
        Ok(())
    }

    /// Create a new directory.
    ///
    /// 1) Allocates a cluster to hold the new directory
    /// 2) Writes out its `.` and `..` entries and blanks the rest
    /// 3) Only then creates the entry naming it in the parent
    ///
    /// That order matters: an entry whose stored cluster is zero reads back as
    /// the root directory, so publishing the name first would let a failure
    /// leave a folder on the card claiming to be root. If anything fails the
    /// cluster is released, since nothing refers to it.
    ///
    /// With `long_name`, the entry gets a long-name chain as well, so a folder
    /// can be named the way a file can. `sfn` is its alias either way.
    pub(crate) fn make_dir<D, T>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        time_source: &T,
        parent: &DirectoryInfo,
        sfn: ShortFileName,
        long_name: Option<&str>,
        att: Attributes,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        // Everything the new directory is made of comes first, and only then
        // does anything in the parent name it. Publishing the name first and
        // filling it in afterwards means a failure in between leaves an entry
        // whose stored cluster is zero -- which is read back as the root
        // directory, so a folder that could not be created appears on the card
        // claiming to be the root.
        let now = time_source.get_timestamp();
        let new_cluster = self.alloc_cluster(block_cache, None, false)?;
        // Nothing names the cluster yet, so a failure here hands it back.
        if let Err(error) = self.build_dir(block_cache, parent.cluster, att, new_cluster, now) {
            self.release_unpublished_cluster(block_cache, new_cluster);
            return Err(error);
        }
        let published = match long_name {
            Some(long_name) => self.write_directory_entry_lfn(
                block_cache,
                parent.cluster,
                long_name,
                sfn,
                att,
                new_cluster,
                0,
                now,
                now,
            ),
            None => self.write_new_directory_entry(
                block_cache,
                time_source,
                parent.cluster,
                sfn,
                att,
                new_cluster,
            ),
        };
        match published {
            Ok(entry) => {
                debug!("Made new dir entry {:?}", entry);
                Ok(())
            }
            // An error from publishing is not proof the name did not land: an
            // SD card can take the sector and fail the status read after it.
            // Freeing a cluster the parent does name hands a live directory's
            // cluster to the next allocation, so the parent is asked first.
            Err(error) => match self.names_cluster(block_cache, parent, new_cluster) {
                // The name landed, and the directory is complete behind it.
                Ok(true) => Ok(()),
                Ok(false) => {
                    self.release_unpublished_cluster(block_cache, new_cluster);
                    Err(error)
                }
                // Unanswerable: a leaked cluster costs space, a freed live
                // one costs the directory.
                Err(_) => Err(error),
            },
        }
    }

    /// Lay out a freshly allocated directory cluster: `.` and `..`, then the
    /// rest of the cluster blank.
    fn build_dir<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        parent: ClusterId,
        att: Attributes,
        new_cluster: ClusterId,
        now: Timestamp,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
    {
        let new_dir_start_block = self.cluster_to_block(new_cluster);
        let fat_type = self.get_fat_type();
        // A blank block
        let block = block_cache.blank_mut(new_dir_start_block);
        // make the "." entry
        let dot_entry_in_child = DirEntry {
            name: crate::ShortFileName::this_dir(),
            mtime: now,
            ctime: now,
            attributes: att,
            // point at ourselves
            cluster: new_cluster,
            size: 0,
            entry_block: new_dir_start_block,
            entry_offset: 0,
        };
        debug!("New dir has {:?}", dot_entry_in_child);
        let mut offset = 0;
        block[offset..offset + OnDiskDirEntry::LEN]
            .copy_from_slice(&dot_entry_in_child.serialize(fat_type)[..]);
        offset += OnDiskDirEntry::LEN;
        // make the ".." entry
        let dot_dot_entry_in_child = DirEntry {
            name: crate::ShortFileName::parent_dir(),
            mtime: now,
            ctime: now,
            attributes: att,
            // point at our parent
            cluster: if parent == ClusterId::ROOT_DIR {
                // indicate parent is root using Cluster(0)
                ClusterId::EMPTY
            } else {
                parent
            },
            size: 0,
            entry_block: new_dir_start_block,
            entry_offset: OnDiskDirEntry::LEN_U32,
        };
        debug!("New dir has {:?}", dot_dot_entry_in_child);
        block[offset..offset + OnDiskDirEntry::LEN]
            .copy_from_slice(&dot_dot_entry_in_child.serialize(fat_type)[..]);

        block_cache.write_back()?;

        for block_idx in new_dir_start_block
            .range(BlockCount(u32::from(self.blocks_per_cluster)))
            .skip(1)
        {
            let _block = block_cache.blank_mut(block_idx);
            block_cache.write_back()?;
        }
        Ok(())
    }

    /// Whether any live entry in `parent` starts at `cluster`.
    fn names_cluster<D>(
        &self,
        block_cache: &mut BlockCache<D>,
        parent: &DirectoryInfo,
        cluster: ClusterId,
    ) -> Result<bool, Error<D::Error>>
    where
        D: BlockDevice,
    {
        let mut named = false;
        self.iterate_dir(block_cache, parent, |entry| {
            if entry.cluster == cluster && !entry.attributes.is_lfn() {
                named = true;
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })?;
        Ok(named)
    }

    /// Hand back a cluster that was allocated but never named.
    ///
    /// This only runs after something else has already failed, so it is best
    /// effort by nature. The free count is adjusted only if the FAT write
    /// actually landed: a count claiming space that is still allocated hands
    /// out clusters which are not there, where a merely pessimistic one only
    /// wastes them.
    fn release_unpublished_cluster<D>(
        &mut self,
        block_cache: &mut BlockCache<D>,
        cluster: ClusterId,
    ) where
        D: BlockDevice,
    {
        if self
            .update_fat(block_cache, cluster, ClusterId::EMPTY)
            .is_ok()
        {
            self.fsinfo_dirty = true;
            if let Some(count) = self.free_clusters_count.as_mut() {
                *count = count.saturating_add(1);
            }
            // Free again, so as good a place as any to look next.
            self.next_free_cluster = Some(cluster);
        }
    }
}

/// Load the boot parameter block from the start of the given partition and
/// determine if the partition contains a valid FAT16 or FAT32 file system.
pub fn parse_volume<D>(
    block_cache: &mut BlockCache<D>,
    lba_start: BlockIdx,
    num_blocks: BlockCount,
) -> Result<VolumeType, Error<D::Error>>
where
    D: BlockDevice,
    D::Error: core::fmt::Debug,
{
    trace!("Reading BPB");
    let block = block_cache.read(lba_start).map_err(Error::DeviceError)?;
    let bpb = Bpb::create_from_bytes(block).map_err(Error::FormatError)?;
    let fat_start = BlockCount(u32::from(bpb.reserved_block_count()));
    let second_fat_start = if bpb.num_fats() == 2 {
        Some(fat_start + BlockCount(bpb.fat_size()))
    } else {
        None
    };
    match bpb.fat_type {
        FatType::Fat16 => {
            if bpb.bytes_per_block() as usize != Block::LEN {
                return Err(Error::BadBlockSize(bpb.bytes_per_block()));
            }
            // FirstDataSector = BPB_ResvdSecCnt + (BPB_NumFATs * FATSz) + RootDirSectors;
            let root_dir_blocks = (u32::from(bpb.root_entries_count()) * OnDiskDirEntry::LEN_U32)
                .div_ceil(Block::LEN_U32);
            let first_root_dir_block =
                fat_start + BlockCount(u32::from(bpb.num_fats()) * bpb.fat_size());
            let first_data_block = first_root_dir_block + BlockCount(root_dir_blocks);
            let volume = FatVolume {
                lba_start,
                num_blocks,
                name: VolumeName {
                    contents: bpb.volume_label(),
                },
                blocks_per_cluster: bpb.blocks_per_cluster(),
                first_data_block,
                fat_start,
                second_fat_start,
                free_clusters_count: None,
                fsinfo_dirty: false,
                next_free_cluster: None,
                known_full: [0..0, 0..0],
                cluster_count: bpb.total_clusters(),
                fat_specific_info: FatSpecificInfo::Fat16(Fat16Info {
                    root_entries_count: bpb.root_entries_count(),
                    first_root_dir_block,
                }),
            };
            Ok(VolumeType::Fat(volume))
        }
        FatType::Fat32 => {
            // FirstDataSector = BPB_ResvdSecCnt + (BPB_NumFATs * FATSz);
            let first_data_block =
                fat_start + BlockCount(u32::from(bpb.num_fats()) * bpb.fat_size());
            // Safe to unwrap since this is a Fat32 Type
            let info_location = bpb.fs_info_block().unwrap();
            let mut volume = FatVolume {
                lba_start,
                num_blocks,
                name: VolumeName {
                    contents: bpb.volume_label(),
                },
                blocks_per_cluster: bpb.blocks_per_cluster(),
                first_data_block,
                fat_start,
                second_fat_start,
                free_clusters_count: None,
                fsinfo_dirty: false,
                next_free_cluster: None,
                known_full: [0..0, 0..0],
                cluster_count: bpb.total_clusters(),
                fat_specific_info: FatSpecificInfo::Fat32(Fat32Info {
                    info_location: lba_start + info_location,
                    first_root_dir_cluster: ClusterId(bpb.first_root_dir_cluster()),
                }),
            };

            // Now we don't need the BPB, update the volume with data from the info sector
            trace!("Reading info block");
            let info_block = block_cache
                .read(lba_start + info_location)
                .map_err(Error::DeviceError)?;
            let info_sector =
                InfoSector::create_from_bytes(info_block).map_err(Error::FormatError)?;
            volume.free_clusters_count = info_sector
                .free_clusters_count()
                .filter(|count| *count <= volume.cluster_count);
            volume.next_free_cluster = info_sector.next_free_cluster();

            Ok(VolumeType::Fat(volume))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_name() {
        let sfn = VolumeName {
            contents: *b"Hello \xA399  ",
        };
        assert_eq!(sfn, VolumeName::create_from_str("Hello £99").unwrap())
    }
}

// ****************************************************************************
//
// End Of File
//
// ****************************************************************************
