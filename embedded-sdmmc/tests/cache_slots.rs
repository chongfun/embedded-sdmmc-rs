//! The block cache holds a FAT sector and a data sector side by side. These
//! check that the two never disagree about the disk: not with each other, not
//! with a manager that has nothing cached, and not after a write has failed.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ops::ControlFlow,
    rc::Rc,
};

use embedded_sdmmc::{
    Block, BlockCache, BlockCount, BlockDevice, BlockIdx, ClusterId, Error, Mode, RawVolume,
    VolumeIdx, VolumeManager,
};

mod utils;

#[derive(Debug, thiserror::Error)]
#[error("refused")]
struct Refused;

/// The test image with this disk's own changes kept beside it, so a disk is
/// cheap to make and to compare. Clones are the same disk.
#[derive(Clone)]
struct Disk {
    image: Rc<Vec<u8>>,
    changed: Rc<RefCell<BTreeMap<u32, Block>>>,
    reads: Rc<RefCell<Vec<u32>>>,
    writes: Rc<Cell<u32>>,
    /// Report this write failed, counting from zero, and whether it lands.
    fail: Rc<Cell<Option<(u32, bool)>>>,
}

impl Disk {
    fn new(image: &Rc<Vec<u8>>) -> Disk {
        Disk {
            image: image.clone(),
            changed: Rc::default(),
            reads: Rc::default(),
            writes: Rc::default(),
            fail: Rc::default(),
        }
    }

    fn block(&self, idx: u32) -> Block {
        if let Some(block) = self.changed.borrow().get(&idx) {
            return block.clone();
        }
        let at = idx as usize * Block::LEN;
        let mut block = Block::new();
        block.copy_from_slice(&self.image[at..at + Block::LEN]);
        block
    }

    /// Reads since the last call.
    fn take_reads(&self) -> Vec<u32> {
        self.reads.take()
    }

    fn contents(&self) -> Vec<(u32, [u8; Block::LEN])> {
        let changed = self.changed.borrow();
        changed.iter().map(|(at, b)| (*at, b.contents)).collect()
    }
}

impl BlockDevice for Disk {
    type Error = Refused;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), Refused> {
        for (at, block) in (start.0..).zip(blocks) {
            self.reads.borrow_mut().push(at);
            *block = self.block(at);
        }
        Ok(())
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), Refused> {
        let number = self.writes.replace(self.writes.get() + 1);
        let failing = self.fail.get().filter(|(at, _)| *at == number);
        if failing.is_none_or(|(_, lands)| lands) {
            for (at, block) in (start.0..).zip(blocks) {
                self.changed.borrow_mut().insert(at, block.clone());
            }
        }
        match failing {
            Some(_) => Err(Refused),
            None => Ok(()),
        }
    }

    fn num_blocks(&self) -> Result<BlockCount, Refused> {
        Ok(BlockCount((self.image.len() / Block::LEN) as u32))
    }
}

type Manager = VolumeManager<Disk, utils::TestTimeSource, 8, 8, 1>;

fn image() -> Rc<Vec<u8>> {
    let device = utils::make_block_device(utils::DISK_SOURCE).expect("disk image");
    let mut image = vec![0u8; device.num_blocks().expect("size").0 as usize * Block::LEN];
    let mut block = [Block::new()];
    for (at, bytes) in image.chunks_exact_mut(Block::LEN).enumerate() {
        device
            .read(&mut block, BlockIdx(at as u32))
            .expect("read the image");
        bytes.copy_from_slice(&block[0][..]);
    }
    Rc::new(image)
}

fn manager(disk: &Disk) -> Manager {
    VolumeManager::new_with_limits(disk.clone(), utils::make_time_source(), 0xAA)
}

/// Where the partition's FAT starts, its size in blocks, and its copies.
fn fat_of(disk: &Disk, partition: usize) -> (u32, u32, u32) {
    let u16_at = |b: &Block, at: usize| u32::from(u16::from_le_bytes([b[at], b[at + 1]]));
    let u32_at = |b: &Block, at: usize| u16_at(b, at) | (u16_at(b, at + 2) << 16);
    let start = u32_at(&disk.block(0), 446 + 16 * partition + 8);
    let bpb = disk.block(start);
    let size = match u16_at(&bpb, 22) {
        0 => u32_at(&bpb, 36),
        size => size,
    };
    (start + u16_at(&bpb, 14), size, u32::from(bpb[16]))
}

fn body(seed: usize, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 7 + i / 512 + seed) as u8).collect()
}

/// Every operation that touches both the FAT and data or directory sectors,
/// on files whose clusters are interleaved. `between` runs after each one.
/// Errors are passed over, since a failed write can make later steps fail.
fn exercise(manager: &Manager, volume: RawVolume, between: &dyn Fn(&Manager)) {
    let root = manager
        .open_root_dir(volume)
        .expect("root")
        .to_directory(manager);
    let step = || between(manager);
    let _ = root.make_dir_in_dir("FROM");
    step();
    let _ = root.make_dir_in_dir_lfn("Another folder");
    step();
    let _ = root.make_dir_in_dir("TO");
    step();
    let (Ok(from), Ok(to)) = (root.open_dir("FROM"), root.open_dir("TO")) else {
        return;
    };

    // Two files growing in turns.
    let (a, b) = (body(1, 60_000), body(2, 60_000));
    if let (Ok(one), Ok(two)) = (
        from.open_file_in_dir("A.DAT", Mode::ReadWriteCreate),
        from.open_file_in_dir("B.DAT", Mode::ReadWriteCreate),
    ) {
        for (a, b) in a.chunks(5_000).zip(b.chunks(5_000)) {
            let _ = one.write(a);
            step();
            let _ = two.write(b);
            step();
        }
        // Rewrite the middle of one, going backwards through its chain.
        let _ = one.seek_from_start(20_100);
        let _ = one.write(&[0xEE; 300]);
        step();
        let _ = one.close();
        step();
        let _ = two.close();
        step();
    }
    if let Ok(file) = from.open_file_in_dir("A.DAT", Mode::ReadWriteAppend) {
        let _ = file.write(&body(3, 9_000));
        step();
        let _ = file.close();
        step();
    }
    if let Ok(file) = from.open_file_in_dir("B.DAT", Mode::ReadWriteTruncate) {
        step();
        let _ = file.write(&body(4, 11_000));
        step();
        let _ = file.close();
        step();
    }

    if let Ok(file) = from.create_file_in_dir_lfn("A longer name than eight.epub") {
        let _ = file.write(&body(5, 7_000));
        let _ = file.close();
        step();
    }
    let _ = from.move_file_in_dir_lfn("A.DAT", &to, "Moved under a long name.dat");
    step();
    let _ = from.move_file_in_dir("B.DAT", &to, "C.DAT");
    step();
    let _ = to.link_file_in_dir("C.DAT", &from, "TWIN.DAT");
    step();
    let _ = to.unlink_entry_in_dir("C.DAT");
    step();

    let names: Vec<String> = (0..20).map(|n| format!("S{n:03}.BIN")).collect();
    for name in &names {
        if let Ok(file) = from.open_file_in_dir(name.as_str(), Mode::ReadWriteCreate) {
            let _ = file.write(name.as_bytes());
            let _ = file.close();
        }
        step();
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    for batch in names.chunks(embedded_sdmmc::MAX_MOVE_BATCH) {
        let _ = from.move_files_in_dir(&to, batch);
        step();
    }

    // Reclaim one file cluster by cluster, and delete another.
    if let Ok(entry) = from.find_directory_entry("TWIN.DAT") {
        let mut chain: Vec<ClusterId> = vec![entry.cluster];
        while let Ok(Some(next)) = from.next_cluster_in_chain(chain[chain.len() - 1]) {
            chain.push(next);
        }
        if from.unlink_entry_in_dir("TWIN.DAT").is_ok() {
            step();
            for cluster in chain {
                let _ = from.free_cluster(cluster);
                step();
            }
        }
    }
    let _ = to.delete_entry_in_dir("S003.BIN");
    step();
}

/// Everything a reader finds in the folders the exercise uses: each entry,
/// its cluster chain, and its bytes.
fn seen(manager: &Manager, volume: RawVolume) -> Vec<String> {
    let mut out = Vec::new();
    let root = manager
        .open_root_dir(volume)
        .expect("root")
        .to_directory(manager);
    for folder in [".", "FROM", "TO"] {
        let Ok(dir) = root.open_dir(folder) else {
            out.push(format!("{folder} is not there"));
            continue;
        };
        let mut entries = Vec::new();
        let listed = dir.iterate_dir(|entry| {
            entries.push(entry.clone());
            ControlFlow::Continue(())
        });
        out.push(format!("{folder} {}", listed.is_ok()));
        for entry in entries {
            let mut chain = vec![entry.cluster.value()];
            let mut whole = false;
            // The image's own 64 MB files say nothing about the exercise.
            while chain.len() < 64 && entry.name.to_string() != "64MB.DAT" {
                let last = ClusterId::new(chain[chain.len() - 1]);
                match dir.next_cluster_in_chain(last) {
                    Ok(Some(next)) => chain.push(next.value()),
                    end => {
                        whole = end.is_ok();
                        break;
                    }
                }
            }
            // A failed write can leave a chain that runs into a free cluster,
            // which `read` does not guard against on FAT16.
            let mut bytes = vec![0u8; if whole { entry.size as usize } else { 0 }];
            let read = match dir.open_file_in_dir(entry.name, Mode::ReadOnly) {
                Ok(file) => file.read(&mut bytes).ok(),
                Err(_) => None,
            };
            let sum = bytes
                .iter()
                .fold(0u64, |sum, b| sum.wrapping_mul(31) + u64::from(*b));
            out.push(format!(
                "{} {} {chain:?} {read:?} {sum}",
                entry.name, entry.size
            ));
        }
    }
    out
}

#[test]
fn what_is_cached_never_changes_what_reaches_the_disk() {
    let image = image();
    for partition in 0..2 {
        let warm = Disk::new(&image);
        let cold = Disk::new(&image);
        for (disk, forget) in [(&warm, false), (&cold, true)] {
            let manager = manager(disk);
            let volume = manager
                .open_raw_volume(VolumeIdx(partition))
                .expect("volume");
            // Borrowing the device drops both slots.
            exercise(&manager, volume, &|manager| {
                if forget {
                    manager.device(|_| ());
                }
            });
            let after = seen(&manager, volume);
            assert!(after.iter().any(|line| line.starts_with("S019.BIN")));
            manager.close_volume(volume).expect("close");
        }
        assert_eq!(warm.writes.get(), cold.writes.get());
        assert!(
            warm.contents() == cold.contents(),
            "partition {partition}: the disks differ"
        );
        assert!(warm.take_reads().len() < cold.take_reads().len());

        let (start, size, copies) = fat_of(&warm, partition);
        assert_eq!(copies, 2);
        for at in start..start + size {
            assert!(
                warm.block(at)[..] == warm.block(at + size)[..],
                "partition {partition}: the FAT copies differ at {at}"
            );
        }
    }
}

/// Fail each write of the exercise in turn, landed or not, and carry on. What
/// the manager then answers from its cache has to be what a manager with an
/// empty one reads from the disk.
#[test]
fn a_failed_write_leaves_nothing_cached_that_the_disk_does_not_hold() {
    let image = image();
    for partition in 0..2 {
        let whole = Disk::new(&image);
        let sound = manager(&whole);
        let volume = sound.open_raw_volume(VolumeIdx(partition)).expect("volume");
        exercise(&sound, volume, &|_| ());
        let writes = whole.writes.get();
        assert!(writes > 300, "{writes} writes");

        for number in 0..writes {
            for lands in [false, true] {
                let disk = Disk::new(&image);
                disk.fail.set(Some((number, lands)));
                let warm = manager(&disk);
                let volume = warm.open_raw_volume(VolumeIdx(partition)).expect("volume");
                // Look right after the write that failed, before the steps
                // that follow have replaced what was cached.
                let checked = Cell::new(false);
                let check = |warm: &Manager| {
                    if disk.writes.get() <= number || checked.replace(true) {
                        return;
                    }
                    let fresh = manager(&disk);
                    let its = fresh.open_raw_volume(VolumeIdx(partition)).expect("volume");
                    assert_eq!(
                        chains_and_names(warm, volume),
                        chains_and_names(&fresh, its),
                        "partition {partition}, write {number}, lands {lands}"
                    );
                };
                exercise(&warm, volume, &check);
                assert!(checked.get());
                let fresh = manager(&disk);
                let its = fresh.open_raw_volume(VolumeIdx(partition)).expect("volume");
                assert_eq!(
                    seen(&warm, volume),
                    seen(&fresh, its),
                    "partition {partition}, write {number}, lands {lands}, at the end"
                );
            }
        }
    }
}

/// As [`seen`], without opening files, for use while some are open.
fn chains_and_names(manager: &Manager, volume: RawVolume) -> Vec<String> {
    let mut out = Vec::new();
    let root = manager
        .open_root_dir(volume)
        .expect("root")
        .to_directory(manager);
    for folder in ["FROM", "TO"] {
        let Ok(dir) = root.open_dir(folder) else {
            continue;
        };
        let mut entries = Vec::new();
        let _ = dir.iterate_dir(|entry| {
            entries.push(entry.clone());
            ControlFlow::Continue(())
        });
        for entry in entries {
            let mut chain = vec![entry.cluster.value()];
            while let (true, Ok(Some(next))) = (
                chain.len() < 64,
                dir.next_cluster_in_chain(ClusterId::new(chain[chain.len() - 1])),
            ) {
                chain.push(next.value());
            }
            out.push(format!("{} {} {chain:?}", entry.name, entry.size));
        }
    }
    out
}

/// Random reads of a fragmented file read each FAT sector under it once.
#[test]
fn reading_a_file_does_not_evict_its_fat_sector() {
    let image = image();
    for partition in 0..2 {
        let disk = Disk::new(&image);
        let manager = manager(&disk);
        let volume = manager
            .open_raw_volume(VolumeIdx(partition))
            .expect("volume");
        exercise(&manager, volume, &|_| ());
        let root = manager
            .open_root_dir(volume)
            .expect("root")
            .to_directory(&manager);
        let to = root.open_dir("TO").expect("TO");
        let mut a = body(1, 60_000);
        a[20_100..20_400].fill(0xEE);
        a.extend(body(3, 9_000));
        let file = to
            .open_long_name_file_in_dir("Moved under a long name.dat", Mode::ReadOnly)
            .expect("open");
        assert_eq!(file.length() as usize, a.len());

        let (start, size, _) = fat_of(&disk, partition);
        manager.device(|_| ());
        disk.take_reads();
        let mut at = 12_345usize;
        for turn in 0..200 {
            at = (at * 1_103 + 12_345) % (a.len() - 1_024);
            if turn % 4 == 0 {
                // Whole blocks go past the cache.
                let at = at / Block::LEN * Block::LEN;
                let mut blocks = [Block::new(), Block::new()];
                file.seek_from_start(at as u32).expect("seek");
                file.read_blocks(&mut blocks).expect("read");
                assert_eq!(blocks[1][..], a[at + Block::LEN..at + 2 * Block::LEN]);
            } else {
                let mut part = [0u8; 40];
                file.seek_from_start(at as u32).expect("seek");
                file.read(&mut part).expect("read");
                assert_eq!(part[..], a[at..at + 40]);
            }
        }
        let fat: Vec<u32> = disk
            .take_reads()
            .into_iter()
            .filter(|at| (start..start + size).contains(at))
            .collect();
        let mut sectors = fat.clone();
        sectors.sort_unstable();
        sectors.dedup();
        assert_eq!(sectors.len(), 1, "the file's chain is in one FAT sector");
        assert_eq!(fat.len(), 1, "partition {partition}");
    }
}

fn cache() -> (Disk, BlockCache<Disk>) {
    let disk = Disk::new(&Rc::new(vec![0; 16 * Block::LEN]));
    (disk.clone(), BlockCache::new(disk))
}

#[test]
fn a_sector_is_never_in_both_slots() {
    let (_, mut cache) = cache();
    let at = BlockIdx(3);
    cache.read_fat(at).expect("read");
    cache.read_mut(at).expect("read")[0] = 1;
    cache.write_back().expect("write");
    assert_eq!(cache.read_fat(at).expect("read")[0], 1);
    cache.read_fat_mut(at).expect("read")[0] = 2;
    cache.write_back_fat(None).expect("write");
    assert_eq!(cache.read(at).expect("read")[0], 2);
    cache.read_fat(at).expect("read");
    cache.blank_mut(at)[0] = 3;
    cache.write_back().expect("write");
    assert_eq!(cache.read_fat(at).expect("read")[0], 3);
    // The second FAT's sector, read as data and then written as a duplicate.
    cache.read(BlockIdx(9)).expect("read");
    cache.read_fat_mut(at).expect("read")[0] = 4;
    cache.write_back_fat(Some(BlockIdx(9))).expect("write");
    assert_eq!(cache.read(BlockIdx(9)).expect("read")[0], 4);
}

#[test]
fn each_slot_drops_its_sector_when_a_write_fails() {
    for failing in 0..2 {
        let (disk, mut cache) = cache();
        disk.fail.set(Some((failing, false)));
        cache.read(BlockIdx(1)).expect("read");
        cache.read_fat_mut(BlockIdx(3)).expect("read")[0] = 1;
        cache
            .write_back_fat(Some(BlockIdx(9)))
            .expect_err("one of the two writes is refused");
        disk.take_reads();
        assert_eq!(
            cache.read_fat(BlockIdx(3)).expect("read")[0],
            failing as u8,
            "what the disk holds"
        );
        cache.read(BlockIdx(1)).expect("read");
        assert_eq!(disk.take_reads(), [3], "the data sector stayed");
    }
    let (disk, mut cache) = cache();
    disk.fail.set(Some((0, false)));
    cache.read_fat(BlockIdx(3)).expect("read");
    cache.read_mut(BlockIdx(1)).expect("read")[0] = 1;
    cache.write_back().expect_err("the write is refused");
    disk.take_reads();
    assert_eq!(cache.read(BlockIdx(1)).expect("read")[0], 0);
    cache.read_fat(BlockIdx(3)).expect("read");
    assert_eq!(disk.take_reads(), [1], "the FAT sector stayed");
}

#[test]
fn only_borrowing_the_device_drops_both_slots() {
    let (disk, mut cache) = cache();
    cache.read(BlockIdx(1)).expect("read");
    cache.read_fat(BlockIdx(3)).expect("read");
    cache
        .read_past(&mut [Block::new(), Block::new()], BlockIdx(5))
        .expect("read");
    disk.take_reads();
    cache.read(BlockIdx(1)).expect("read");
    cache.read_fat(BlockIdx(3)).expect("read");
    assert!(disk.take_reads().is_empty());
    let _ = cache.block_device();
    cache.read(BlockIdx(1)).expect("read");
    cache.read_fat(BlockIdx(3)).expect("read");
    assert_eq!(disk.take_reads(), [1, 3]);
}

/// The disk's own errors reach the caller as device errors.
#[test]
fn a_refused_fat_write_is_a_device_error() {
    let disk = Disk::new(&image());
    let manager = manager(&disk);
    let volume = manager.open_raw_volume(VolumeIdx(1)).expect("volume");
    let root = manager
        .open_root_dir(volume)
        .expect("root")
        .to_directory(&manager);
    disk.fail.set(Some((0, false)));
    assert!(matches!(
        root.make_dir_in_dir("NEW"),
        Err(Error::DeviceError(Refused))
    ));
}
