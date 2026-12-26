//! The Volume Manager implementation.
//!
//! The volume manager handles partitions and open files on a block device.

use core::cell::RefCell;
use core::convert::TryFrom;
use core::ops::{ControlFlow, DerefMut};

use byteorder::{ByteOrder, LittleEndian};
use heapless::Vec;

use crate::{
    Block, BlockCache, BlockCount, BlockDevice, BlockIdx, Error, PARTITION_ID_FAT16,
    PARTITION_ID_FAT16_LBA, PARTITION_ID_FAT16_SMALL, PARTITION_ID_FAT32_CHS_LBA,
    PARTITION_ID_FAT32_LBA, RawVolume, ShortFileName, Volume, VolumeIdx, VolumeInfo, VolumeType,
    debug, fat,
    filesystem::{
        Attributes, ClusterId, DirEntry, DirectoryInfo, FileInfo, HandleGenerator, LfnBuffer,
        MAX_FILE_SIZE, Mode, RawDirectory, RawFile, SeekCheckpoints, TimeSource, ToShortFileName,
    },
    trace,
};

/// The most names one [`VolumeManager::move_files_in_dir`] call takes. Each
/// costs a copy of its directory entry on the stack while the batch runs.
pub const MAX_MOVE_BATCH: usize = 16;

/// What [`VolumeManager::move_files_in_dir`] did with one name.
#[cfg_attr(feature = "defmt-log", derive(defmt::Format))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveFate {
    /// Linked in the destination and unlinked from the source.
    Moved,
    /// Not in the source directory. Nothing was written for it.
    NotFound,
    /// The destination already answers to the name. The source is untouched.
    AlreadyExists,
}

/// Wraps a block device and gives access to the FAT-formatted volumes within
/// it.
///
/// Tracks which files and directories are open, to prevent you from deleting
/// a file or directory you currently have open.
#[derive(Debug)]
pub struct VolumeManager<
    D,
    T,
    const MAX_DIRS: usize = 4,
    const MAX_FILES: usize = 4,
    const MAX_VOLUMES: usize = 1,
> where
    D: BlockDevice,
    T: TimeSource,
{
    time_source: T,
    data: RefCell<VolumeManagerData<D, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>,
}

impl<D, T> VolumeManager<D, T, 4, 4>
where
    D: BlockDevice,
    T: TimeSource,
{
    /// Create a new Volume Manager using a generic `BlockDevice`. From this
    /// object we can open volumes (partitions) and with those we can open
    /// files.
    ///
    /// This creates a `VolumeManager` with default values
    /// MAX_DIRS = 4, MAX_FILES = 4, MAX_VOLUMES = 1. Call `VolumeManager::new_with_limits(block_device, time_source)`
    /// if you need different limits.
    pub fn new(block_device: D, time_source: T) -> Self {
        // Pick a random starting point for the IDs that's not zero, because
        // zero doesn't stand out in the logs.
        Self::new_with_limits(block_device, time_source, 5000)
    }
}

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    VolumeManager<D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: BlockDevice,
    T: TimeSource,
{
    /// Create a new Volume Manager using a generic `BlockDevice`. From this
    /// object we can open volumes (partitions) and with those we can open
    /// files.
    ///
    /// You can also give an offset for all the IDs this volume manager
    /// generates, which might help you find the IDs in your logs when
    /// debugging.
    pub fn new_with_limits(block_device: D, time_source: T, id_offset: u32) -> Self {
        debug!("Creating new embedded-sdmmc::VolumeManager");
        VolumeManager {
            time_source,
            data: RefCell::new(VolumeManagerData {
                block_cache: BlockCache::new(block_device),
                checkpoints: SeekCheckpoints::new(),
                id_generator: HandleGenerator::new(id_offset),
                open_volumes: Vec::new(),
                open_dirs: Vec::new(),
                open_files: Vec::new(),
            }),
        }
    }

    /// Temporarily get access to the underlying block device.
    ///
    /// Do not change the FAT of an open volume here. A cluster freed this way
    /// may not be found until the volume is opened again.
    pub fn device<R, F>(&self, f: F) -> R
    where
        F: FnOnce(&mut D) -> R,
    {
        let mut data = self.data.borrow_mut();

        // The caller may write any block, FAT sectors included.
        data.checkpoints.clear();
        f(data.block_cache.block_device())
    }

    /// Get a volume (or partition) based on entries in the Master Boot Record.
    ///
    /// We do not support GUID Partition Table disks. Nor do we support any
    /// concept of drive letters - that is for a higher layer to handle.
    pub fn open_volume(
        &self,
        volume_idx: VolumeIdx,
    ) -> Result<Volume<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>, Error<D::Error>> {
        let v = self.open_raw_volume(volume_idx)?;
        Ok(v.to_volume(self))
    }

    /// Get a volume (or partition) based on entries in the Master Boot Record.
    ///
    /// We do not support GUID Partition Table disks. Nor do we support any
    /// concept of drive letters - that is for a higher layer to handle.
    ///
    /// <div class="warning">
    ///
    /// This function gives you a [`RawVolume`] and when you are finished with
    /// it, you **must** close the volume by calling
    /// [`VolumeManager::close_volume`] otherwise you will leak internal
    /// resources.
    ///
    /// </div>
    ///
    /// If you want a volume handle that closes itself on drop, see
    /// [`Volume`](crate::Volume).
    pub fn open_raw_volume(&self, volume_idx: VolumeIdx) -> Result<RawVolume, Error<D::Error>> {
        const PARTITION1_START: usize = 446;
        const PARTITION2_START: usize = PARTITION1_START + PARTITION_INFO_LENGTH;
        const PARTITION3_START: usize = PARTITION2_START + PARTITION_INFO_LENGTH;
        const PARTITION4_START: usize = PARTITION3_START + PARTITION_INFO_LENGTH;
        const FOOTER_START: usize = 510;
        const FOOTER_VALUE: u16 = 0xAA55;
        const PARTITION_INFO_LENGTH: usize = 16;
        const PARTITION_INFO_STATUS_INDEX: usize = 0;
        const PARTITION_INFO_TYPE_INDEX: usize = 4;
        const PARTITION_INFO_LBA_START_INDEX: usize = 8;
        const PARTITION_INFO_NUM_BLOCKS_INDEX: usize = 12;

        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;

        if data.open_volumes.is_full() {
            return Err(Error::TooManyOpenVolumes);
        }

        for v in data.open_volumes.iter() {
            if v.idx == volume_idx {
                return Err(Error::VolumeAlreadyOpen);
            }
        }

        let (part_type, lba_start, num_blocks) = {
            trace!("Reading partition table");
            let block = data
                .block_cache
                .read(BlockIdx(0))
                .map_err(Error::DeviceError)?;
            // We only support Master Boot Record (MBR) partitioned cards, not
            // GUID Partition Table (GPT)
            if LittleEndian::read_u16(&block[FOOTER_START..FOOTER_START + 2]) != FOOTER_VALUE {
                return Err(Error::FormatError("Invalid MBR signature"));
            }
            let partition = match volume_idx {
                VolumeIdx(0) => {
                    &block[PARTITION1_START..(PARTITION1_START + PARTITION_INFO_LENGTH)]
                }
                VolumeIdx(1) => {
                    &block[PARTITION2_START..(PARTITION2_START + PARTITION_INFO_LENGTH)]
                }
                VolumeIdx(2) => {
                    &block[PARTITION3_START..(PARTITION3_START + PARTITION_INFO_LENGTH)]
                }
                VolumeIdx(3) => {
                    &block[PARTITION4_START..(PARTITION4_START + PARTITION_INFO_LENGTH)]
                }
                _ => {
                    return Err(Error::NoSuchVolume);
                }
            };
            // Only 0x80 and 0x00 are valid (bootable, and non-bootable)
            if (partition[PARTITION_INFO_STATUS_INDEX] & 0x7F) != 0x00 {
                return Err(Error::FormatError("Invalid partition status"));
            }
            let lba_start = LittleEndian::read_u32(
                &partition[PARTITION_INFO_LBA_START_INDEX..(PARTITION_INFO_LBA_START_INDEX + 4)],
            );
            let num_blocks = LittleEndian::read_u32(
                &partition[PARTITION_INFO_NUM_BLOCKS_INDEX..(PARTITION_INFO_NUM_BLOCKS_INDEX + 4)],
            );
            (
                partition[PARTITION_INFO_TYPE_INDEX],
                BlockIdx(lba_start),
                BlockCount(num_blocks),
            )
        };
        match part_type {
            PARTITION_ID_FAT32_CHS_LBA
            | PARTITION_ID_FAT32_LBA
            | PARTITION_ID_FAT16_LBA
            | PARTITION_ID_FAT16
            | PARTITION_ID_FAT16_SMALL => {
                let volume = fat::parse_volume(&mut data.block_cache, lba_start, num_blocks)?;
                let id = RawVolume(data.id_generator.generate());
                let info = VolumeInfo {
                    raw_volume: id,
                    idx: volume_idx,
                    volume_type: volume,
                };
                // We already checked for space
                data.open_volumes.push(info).unwrap();
                Ok(id)
            }
            _ => Err(Error::FormatError("Partition type not supported")),
        }
    }

    /// Open the volume's root directory.
    ///
    /// You can then read the directory entries with `iterate_dir`, or you can
    /// use `open_file_in_dir`.
    ///
    /// <div class="warning">
    ///
    /// This function gives you a [`RawDirectory`] and when you are finished
    /// with it, you **must** close the directory by calling
    /// [`VolumeManager::close_dir`] otherwise you will leak internal
    /// resources.
    ///
    /// </div>
    ///
    /// If you want a directory handle that closes itself on drop, see
    /// [`Directory`](crate::Directory).
    pub fn open_root_dir(&self, volume: RawVolume) -> Result<RawDirectory, Error<D::Error>> {
        debug!("Opening root on {:?}", volume);

        // Opening a root directory twice is OK
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;

        let directory_id = RawDirectory(data.id_generator.generate());
        let dir_info = DirectoryInfo {
            raw_volume: volume,
            cluster: ClusterId::ROOT_DIR,
            raw_directory: directory_id,
        };

        data.open_dirs
            .push(dir_info)
            .map_err(|_| Error::TooManyOpenDirs)?;

        debug!("Opened root on {:?}, got {:?}", volume, directory_id);

        Ok(directory_id)
    }

    /// Open a directory.
    ///
    /// You can then read the directory entries with `iterate_dir` and `open_file_in_dir`.
    ///
    /// Passing "." as the name results in opening the `parent_dir` a second time.
    ///
    /// <div class="warning">
    ///
    /// This function gives you a [`RawDirectory`] and when you are finished
    /// with it, you **must** close the directory by calling
    /// [`VolumeManager::close_dir`] otherwise you will leak internal
    /// resources.
    ///
    /// </div>
    ///
    /// If you want a directory handle that closes itself on drop, see
    /// [`Directory`](crate::Directory).
    pub fn open_dir<N>(
        &self,
        parent_dir: RawDirectory,
        name: N,
    ) -> Result<RawDirectory, Error<D::Error>>
    where
        N: ToShortFileName,
    {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        if data.open_dirs.is_full() {
            return Err(Error::TooManyOpenDirs);
        }

        // Find dir by ID
        let parent_dir_idx = data.get_dir_by_id(parent_dir)?;
        let volume_idx = data.get_volume_by_id(data.open_dirs[parent_dir_idx].raw_volume)?;
        let short_file_name = name.to_short_filename().map_err(Error::FilenameError)?;

        // Open the directory

        // Should we short-cut? (root dir doesn't have ".")
        if short_file_name == ShortFileName::this_dir() {
            let directory_id = RawDirectory(data.id_generator.generate());
            let dir_info = DirectoryInfo {
                raw_directory: directory_id,
                raw_volume: data.open_volumes[volume_idx].raw_volume,
                cluster: data.open_dirs[parent_dir_idx].cluster,
            };

            data.open_dirs
                .push(dir_info)
                .map_err(|_| Error::TooManyOpenDirs)?;

            return Ok(directory_id);
        }

        // ok we'll actually look for the directory then

        let dir_entry = match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.find_directory_entry(
                &mut data.block_cache,
                &data.open_dirs[parent_dir_idx],
                &short_file_name,
            )?,
        };

        debug!("Found dir entry: {:?}", dir_entry);

        if !dir_entry.attributes.is_directory() {
            return Err(Error::OpenedFileAsDir);
        }

        // We don't check if the directory is already open - directories hold
        // no cached state and so opening a directory twice is allowable.

        // Remember this open directory.
        let directory_id = RawDirectory(data.id_generator.generate());
        let dir_info = DirectoryInfo {
            raw_directory: directory_id,
            raw_volume: data.open_volumes[volume_idx].raw_volume,
            cluster: dir_entry.cluster,
        };

        data.open_dirs
            .push(dir_info)
            .map_err(|_| Error::TooManyOpenDirs)?;

        Ok(directory_id)
    }

    /// Close a directory.
    ///
    /// This releases internal resources and renders the given
    /// [`RawDirectory`] unusable (although you should discard the value
    /// rather than relying on getting an error if you do attempt to use it
    /// again).
    pub fn close_dir(&self, directory: RawDirectory) -> Result<(), Error<D::Error>> {
        debug!("Closing {:?}", directory);
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;

        for (idx, info) in data.open_dirs.iter().enumerate() {
            if directory == info.raw_directory {
                data.open_dirs.swap_remove(idx);
                return Ok(());
            }
        }
        Err(Error::BadHandle)
    }

    /// Close a volume.
    ///
    /// You can't close it if there are any files or directories open on it.
    ///
    /// If the info sector update (which is non-critical) fails, the volume is
    /// closed anyway and the resulting error is returned.
    ///
    /// This releases internal resources and renders the given
    /// [`RawVolume`] unusable (although you should discard the value rather
    /// than relying on getting an error if you do attempt to use it again).
    pub fn close_volume(&self, volume: RawVolume) -> Result<(), Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        for f in data.open_files.iter() {
            if f.raw_volume == volume {
                return Err(Error::VolumeStillInUse);
            }
        }

        for d in data.open_dirs.iter() {
            if d.raw_volume == volume {
                return Err(Error::VolumeStillInUse);
            }
        }

        let volume_idx = data.get_volume_by_id(volume)?;

        let update_result = match &mut data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.update_info_sector(&mut data.block_cache),
        };

        data.open_volumes.swap_remove(volume_idx);

        update_result
    }

    /// Look in a directory for a named file.
    ///
    /// You will either get [`DirEntry`] with a matching file name, or an
    /// error. The [`DirEntry`] will give you the file size, creation date,
    /// etc.
    ///
    /// You can just drop the [`DirEntry`] when you are done with it - it's a
    /// stand-alone object and takes up no resources in this Volume Manager.
    ///
    /// # Open Files
    ///
    /// The file length and last update time may be wrong for any currently
    /// open files that have not been flushed.
    pub fn find_directory_entry<N>(
        &self,
        directory: RawDirectory,
        name: N,
    ) -> Result<DirEntry, Error<D::Error>>
    where
        N: ToShortFileName,
    {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let directory_idx = data.get_dir_by_id(directory)?;
        let volume_idx = data.get_volume_by_id(data.open_dirs[directory_idx].raw_volume)?;
        match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                let sfn = name.to_short_filename().map_err(Error::FilenameError)?;
                fat.find_directory_entry(
                    &mut data.block_cache,
                    &data.open_dirs[directory_idx],
                    &sfn,
                )
            }
        }
    }

    /// Call a callback function for each directory entry in a directory.
    ///
    /// Long File Names will be ignored.
    ///
    /// <div class="warning">
    ///
    /// Do not attempt to call any methods on the VolumeManager or any of its
    /// handles from inside the callback. You will get a lock error because the
    /// object is already locked in order to do the iteration.
    ///
    /// </div>
    ///
    /// # Open Files
    ///
    /// The file length and last update time may be wrong for any currently
    /// open files that have not been flushed.
    pub fn iterate_dir<F>(
        &self,
        directory: RawDirectory,
        mut func: F,
    ) -> Result<(), Error<D::Error>>
    where
        F: FnMut(&DirEntry) -> ControlFlow<()>,
    {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let directory_idx = data.get_dir_by_id(directory)?;
        let volume_idx = data.get_volume_by_id(data.open_dirs[directory_idx].raw_volume)?;
        match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                fat.iterate_dir(
                    &mut data.block_cache,
                    &data.open_dirs[directory_idx],
                    |de| {
                        // Hide all the LFN directory entries
                        if !de.attributes.is_lfn() {
                            func(de)
                        } else {
                            ControlFlow::Continue(())
                        }
                    },
                )
            }
        }
    }

    /// Call a callback function for each directory entry in a directory, and
    /// process Long File Names.
    ///
    /// You must supply a [`LfnBuffer`] this API can use to temporarily hold the
    /// Long File Name. If you pass one that isn't large enough, any Long File
    /// Names that don't fit will be ignored and presented as if they only had a
    /// Short File Name.
    ///
    /// <div class="warning">
    ///
    /// Do not attempt to call any methods on the VolumeManager or any of its
    /// handles from inside the callback. You will get a lock error because the
    /// object is already locked in order to do the iteration.
    ///
    /// </div>
    ///
    /// # Open Files
    ///
    /// The file length and last update time may be wrong for any currently
    /// open files that have not been flushed.
    pub fn iterate_dir_lfn<F>(
        &self,
        directory: RawDirectory,
        lfn_buffer: &mut LfnBuffer<'_>,
        func: F,
    ) -> Result<(), Error<D::Error>>
    where
        F: FnMut(&DirEntry, Option<&str>) -> ControlFlow<()>,
    {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let directory_idx = data.get_dir_by_id(directory)?;
        let volume_idx = data.get_volume_by_id(data.open_dirs[directory_idx].raw_volume)?;

        match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                // This API doesn't care about the on-disk directory entry, so we discard it
                fat.iterate_dir_lfn(
                    &mut data.block_cache,
                    lfn_buffer,
                    &data.open_dirs[directory_idx],
                    func,
                )
            }
        }
    }

    /// Open a file with the given short file name, in the given directory.
    ///
    /// <div class="warning">
    ///
    /// This function gives you a [`RawFile`] and when you are finished with
    /// it, you **must** close the file by calling
    /// [`VolumeManager::close_file`] otherwise you will leak internal
    /// resources and/or suffer file-system corruption and data loss.
    ///
    /// </div>
    ///
    /// If you want a file handle that closes itself on drop, see
    /// [`File`](crate::File).
    pub fn open_file_in_dir<N>(
        &self,
        directory: RawDirectory,
        name: N,
        mode: Mode,
    ) -> Result<RawFile, Error<D::Error>>
    where
        N: ToShortFileName,
    {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        // This check is load-bearing - we do an unchecked push later.
        if data.open_files.is_full() {
            return Err(Error::TooManyOpenFiles);
        }

        let directory_idx = data.get_dir_by_id(directory)?;
        let volume_id = data.open_dirs[directory_idx].raw_volume;
        let volume_idx = data.get_volume_by_id(volume_id)?;
        let volume_info = &data.open_volumes[volume_idx];
        let sfn = name.to_short_filename().map_err(Error::FilenameError)?;

        let dir_entry = match &volume_info.volume_type {
            VolumeType::Fat(fat) => fat.find_directory_entry(
                &mut data.block_cache,
                &data.open_dirs[directory_idx],
                &sfn,
            ),
        };

        let dir_entry = match dir_entry {
            Ok(entry) => {
                // we are opening an existing file
                Some(entry)
            }
            Err(Error::NotFound)
                if (mode == Mode::ReadWriteCreate)
                    | (mode == Mode::ReadWriteCreateOrTruncate)
                    | (mode == Mode::ReadWriteCreateOrAppend) =>
            {
                // We are opening a non-existant file, but that's OK because they
                // asked us to create it
                None
            }
            Err(Error::NotFound) => {
                // We are opening a non-existant file, and that's not OK.
                return Err(Error::NotFound);
            }
            // A lookup that failed for any other reason did not establish
            // that the file is missing. Reporting it as NotFound would tell
            // a caller that the name is free -- and in the create modes
            // above, would go on to create a second entry for a name that
            // may well already exist.
            Err(error) => return Err(error),
        };

        // Check if it's open already
        if let Some(dir_entry) = &dir_entry {
            if data.file_is_open(volume_info.raw_volume, dir_entry) {
                return Err(Error::FileAlreadyOpen);
            }
        }

        let mode = solve_mode_variant(mode, dir_entry.is_some());

        match mode {
            Mode::ReadWriteCreate => {
                if dir_entry.is_some() {
                    return Err(Error::FileAlreadyExists);
                }
                let cluster = data.open_dirs[directory_idx].cluster;
                let att = Attributes::create_from_fat(0);
                let volume_idx = data.get_volume_by_id(volume_id)?;
                let entry = match &mut data.open_volumes[volume_idx].volume_type {
                    VolumeType::Fat(fat) => fat.write_new_directory_entry(
                        &mut data.block_cache,
                        &self.time_source,
                        cluster,
                        sfn,
                        att,
                        ClusterId::EMPTY,
                    )?,
                };

                let file_id = RawFile(data.id_generator.generate());

                let file = FileInfo {
                    raw_file: file_id,
                    raw_volume: volume_id,
                    current_cluster: (0, entry.cluster),
                    current_offset: 0,
                    mode,
                    entry,
                    dirty: false,
                };

                // Remember this open file - can't be full as we checked already
                unsafe {
                    data.open_files.push_unchecked(file);
                }

                Ok(file_id)
            }
            _ => {
                // Safe to unwrap, since we actually have an entry if we got here
                let dir_entry = dir_entry.unwrap();

                if dir_entry.attributes.is_read_only() && mode != Mode::ReadOnly {
                    return Err(Error::ReadOnly);
                }

                if dir_entry.attributes.is_directory() {
                    return Err(Error::OpenedDirAsFile);
                }

                // Check it's not already open
                if data.file_is_open(volume_id, &dir_entry) {
                    return Err(Error::FileAlreadyOpen);
                }

                let mode = solve_mode_variant(mode, true);
                let raw_file = RawFile(data.id_generator.generate());

                let file = match mode {
                    Mode::ReadOnly => FileInfo {
                        raw_file,
                        raw_volume: volume_id,
                        current_cluster: (0, dir_entry.cluster),
                        current_offset: 0,
                        mode,
                        entry: dir_entry,
                        dirty: false,
                    },
                    Mode::ReadWriteAppend => {
                        let mut file = FileInfo {
                            raw_file,
                            raw_volume: volume_id,
                            current_cluster: (0, dir_entry.cluster),
                            current_offset: 0,
                            mode,
                            entry: dir_entry,
                            dirty: false,
                        };
                        // seek_from_end with 0 can't fail
                        file.seek_from_end(0).ok();
                        file
                    }
                    Mode::ReadWriteTruncate => {
                        let mut file = FileInfo {
                            raw_file,
                            raw_volume: volume_id,
                            current_cluster: (0, dir_entry.cluster),
                            current_offset: 0,
                            mode,
                            entry: dir_entry,
                            dirty: false,
                        };
                        let tail = match &data.open_volumes[volume_idx].volume_type {
                            VolumeType::Fat(fat) => {
                                fat.truncation_tail(&mut data.block_cache, file.entry.cluster)?
                            }
                        };
                        file.update_length(0);
                        match &mut data.open_volumes[volume_idx].volume_type {
                            VolumeType::Fat(fat) => {
                                file.entry.mtime = self.time_source.get_timestamp();
                                // Publish the shorter length before detaching or
                                // freeing any clusters. A failed FAT write cannot
                                // leave a live entry claiming freed data.
                                fat.write_entry_to_disk(&mut data.block_cache, &file.entry)?;
                                data.checkpoints.clear();
                                fat.truncate_cluster_chain(
                                    &mut data.block_cache,
                                    file.entry.cluster,
                                    tail,
                                )?;
                            }
                        };

                        file
                    }
                    _ => return Err(Error::Unsupported),
                };

                // Remember this open file - can't be full as we checked already
                unsafe {
                    data.open_files.push_unchecked(file);
                }

                Ok(raw_file)
            }
        }
    }

    /// Open a file with the given Unicode long file name, in the given directory.
    ///
    /// You can only open existing long-file-name files - you cannot create them.
    ///
    /// <div class="warning">
    ///
    /// This function gives you a [`RawFile`] and when you are finished with
    /// it, you **must** close the file by calling
    /// [`VolumeManager::close_file`] otherwise you will leak internal
    /// resources and/or suffer file-system corruption and data loss.
    ///
    /// </div>
    ///
    /// If you want a file handle that closes itself on drop, see
    /// [`File`](crate::File).
    pub fn open_long_name_file_in_dir(
        &self,
        directory: RawDirectory,
        name: &str,
        mode: Mode,
    ) -> Result<RawFile, Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        // This check is load-bearing - we do an unchecked push later.
        if data.open_files.is_full() {
            return Err(Error::TooManyOpenFiles);
        }

        let directory_idx = data.get_dir_by_id(directory)?;
        let volume_id = data.open_dirs[directory_idx].raw_volume;
        let volume_idx = data.get_volume_by_id(volume_id)?;
        let volume_info = &data.open_volumes[volume_idx];

        let dir_entry = match &volume_info.volume_type {
            VolumeType::Fat(fat) => fat.find_directory_entry_by_lfn(
                &mut data.block_cache,
                &data.open_dirs[directory_idx],
                name,
            ),
        };

        let dir_entry = match dir_entry {
            Ok(entry) => {
                // we are opening an existing file
                entry
            }
            Err(Error::NotFound) => {
                // Either the file is not there and we were asked to open it,
                // or it is not there and we were asked to create it -- which
                // this call cannot do with a long name. Both are NotFound.
                return Err(Error::NotFound);
            }
            // A lookup that failed for any other reason did not establish that
            // the file is missing, and saying it did would tell the caller
            // something about the volume that was never read.
            Err(error) => return Err(error),
        };

        // Check if it's open already
        if data.file_is_open(volume_info.raw_volume, &dir_entry) {
            return Err(Error::FileAlreadyOpen);
        }

        let mode = solve_mode_variant(mode, true);

        match mode {
            Mode::ReadWriteCreate => Err(Error::FileAlreadyExists),
            _ => {
                if dir_entry.attributes.is_read_only() && mode != Mode::ReadOnly {
                    return Err(Error::ReadOnly);
                }

                if dir_entry.attributes.is_directory() {
                    return Err(Error::OpenedDirAsFile);
                }

                // Check it's not already open
                if data.file_is_open(volume_id, &dir_entry) {
                    return Err(Error::FileAlreadyOpen);
                }

                let mode = solve_mode_variant(mode, true);
                let raw_file = RawFile(data.id_generator.generate());

                let file = match mode {
                    Mode::ReadOnly => FileInfo {
                        raw_file,
                        raw_volume: volume_id,
                        current_cluster: (0, dir_entry.cluster),
                        current_offset: 0,
                        mode,
                        entry: dir_entry,
                        dirty: false,
                    },
                    Mode::ReadWriteAppend => {
                        let mut file = FileInfo {
                            raw_file,
                            raw_volume: volume_id,
                            current_cluster: (0, dir_entry.cluster),
                            current_offset: 0,
                            mode,
                            entry: dir_entry,
                            dirty: false,
                        };
                        // seek_from_end with 0 can't fail
                        file.seek_from_end(0).ok();
                        file
                    }
                    Mode::ReadWriteTruncate => {
                        let mut file = FileInfo {
                            raw_file,
                            raw_volume: volume_id,
                            current_cluster: (0, dir_entry.cluster),
                            current_offset: 0,
                            mode,
                            entry: dir_entry,
                            dirty: false,
                        };
                        let tail = match &data.open_volumes[volume_idx].volume_type {
                            VolumeType::Fat(fat) => {
                                fat.truncation_tail(&mut data.block_cache, file.entry.cluster)?
                            }
                        };
                        file.update_length(0);
                        match &mut data.open_volumes[volume_idx].volume_type {
                            VolumeType::Fat(fat) => {
                                file.entry.mtime = self.time_source.get_timestamp();
                                // Publish the shorter length before detaching or
                                // freeing any clusters. A failed FAT write cannot
                                // leave a live entry claiming freed data.
                                fat.write_entry_to_disk(&mut data.block_cache, &file.entry)?;
                                data.checkpoints.clear();
                                fat.truncate_cluster_chain(
                                    &mut data.block_cache,
                                    file.entry.cluster,
                                    tail,
                                )?;
                            }
                        };

                        file
                    }
                    _ => return Err(Error::Unsupported),
                };

                // Remember this open file - can't be full as we checked already
                unsafe {
                    data.open_files.push_unchecked(file);
                }

                Ok(raw_file)
            }
        }
    }

    /// Create a directory with a VFAT long name.
    ///
    /// The folder is named the way a file is: the name the caller gives is
    /// kept as-is, and the 8.3 alias every FAT entry needs is derived from it
    /// and made unique within this directory. The alias is never the name --
    /// see [`Self::create_file_in_dir_lfn`].
    ///
    /// Fails with [`Error::DirAlreadyExists`] or [`Error::FileAlreadyExists`]
    /// if the name is taken, compared the same way as for a file.
    pub fn make_dir_in_dir_lfn(
        &self,
        directory: RawDirectory,
        long_name: &str,
    ) -> Result<(), Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let directory_idx = data.get_dir_by_id(directory)?;
        let volume_id = data.open_dirs[directory_idx].raw_volume;
        let volume_idx = data.get_volume_by_id(volume_id)?;

        data.check_name_is_free(volume_idx, directory_idx, long_name)?;

        let sfn = match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.generate_short_alias(
                &mut data.block_cache,
                &data.open_dirs[directory_idx],
                long_name,
            )?,
        };

        let att = Attributes::create_from_fat(Attributes::DIRECTORY);
        match &mut data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.make_dir(
                &mut data.block_cache,
                &self.time_source,
                &data.open_dirs[directory_idx],
                sfn,
                Some(long_name),
                att,
            )?,
        };
        Ok(())
    }

    /// Create a file with a VFAT long name.
    ///
    /// The file is created under the name given, kept as written. Every FAT
    /// entry also needs an 8.3 short name, and that alias is derived here
    /// rather than asked for: it has to be unique within the directory, and
    /// the directory is the only thing that can decide that. It is an artefact
    /// of the format, not part of the name -- callers should not show it to
    /// anyone or store it as identity, since the same long name in a different
    /// directory may well get a different one.
    ///
    /// This only creates; it returns [`Error::FileAlreadyExists`] if the name
    /// is already present. A directory has one namespace spanning every
    /// entry's long name and short name together, so an existing entry's alias
    /// can be what the new name collides with.
    ///
    /// Names are compared with case ignored, by lowercasing: ASCII and the
    /// accented Latin, Greek and Cyrillic pairs all collide as they should.
    /// This is case mapping rather than full Unicode case folding, so a
    /// handful of characters that fold together without lowercasing alike --
    /// Greek final sigma being the usual example -- are still treated as
    /// different names. Nor is anything normalised: a composed and a
    /// decomposed spelling of the same word are different names.
    pub fn create_file_in_dir_lfn(
        &self,
        directory: RawDirectory,
        long_name: &str,
    ) -> Result<RawFile, Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        if data.open_files.is_full() {
            return Err(Error::TooManyOpenFiles);
        }

        let directory_idx = data.get_dir_by_id(directory)?;
        let volume_id = data.open_dirs[directory_idx].raw_volume;
        let volume_idx = data.get_volume_by_id(volume_id)?;
        // The name has to be free before an alias is derived from it, so a
        // rejected name costs one scan rather than a scan per candidate.
        data.check_name_is_free(volume_idx, directory_idx, long_name)?;
        let short_alias = match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.generate_short_alias(
                &mut data.block_cache,
                &data.open_dirs[directory_idx],
                long_name,
            )?,
        };

        let cluster = data.open_dirs[directory_idx].cluster;
        let attributes = Attributes::create_from_fat(0);
        let entry = match &mut data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.write_new_directory_entry_lfn(
                &mut data.block_cache,
                &self.time_source,
                cluster,
                long_name,
                short_alias,
                attributes,
            )?,
        };

        let file_id = RawFile(data.id_generator.generate());
        let file = FileInfo {
            raw_file: file_id,
            raw_volume: volume_id,
            current_cluster: (0, entry.cluster),
            current_offset: 0,
            mode: Mode::ReadWriteCreate,
            entry,
            dirty: false,
        };
        unsafe {
            data.open_files.push_unchecked(file);
        }
        Ok(file_id)
    }

    /// Move a file to another name, in this or another directory on the same
    /// volume.
    ///
    /// No file data is read or copied and none of its clusters are allocated
    /// or freed: the file keeps the chain it already has, and only the
    /// directory entries naming it change. Moving a book across a card costs
    /// two directory writes rather than its own length in reads and writes.
    /// The destination *directory* may still have to grow by a cluster to
    /// hold the new entry, as it would for any other file created in it.
    ///
    /// Those two writes cannot be made one, so a crash between them leaves the
    /// chain with both names. That is the only way to observe it -- this call
    /// owns both halves, so no caller ever holds a handle while it is true.
    /// Recovery is to unlink the name you do not want with
    /// [`Self::unlink_entry_in_dir`], which takes the name away and leaves the
    /// chain alone. Do not open it and truncate it: that frees clusters the
    /// surviving name still points at. A caller that needs to know which name
    /// it meant to keep has to record that intent durably before starting.
    ///
    /// If the destination is written but unlinking the source reports an
    /// error, the source is looked for again before anything is undone,
    /// because an error from a write is not proof the write did not land: an
    /// SD card can take the sector and then fail the status read after it.
    /// A source still there is a move that did not happen, so the destination
    /// is unlinked again and the original error returned; should that unlink
    /// fail too, both names are left in place and the error is still returned
    /// -- the same state a crash leaves, recovered the same way. A source that
    /// is gone is a move that did happen, and returns `Ok`. A directory that
    /// will not answer leaves the destination alone and returns the error:
    /// possibly two names, which recovery handles, rather than possibly none,
    /// which it cannot.
    ///
    /// Fails with:
    ///
    /// - [`Error::NotFound`] if `source_name` is not in `source_directory`.
    /// - [`Error::FileAlreadyOpen`] if the source is open. Its directory entry
    ///   is only brought up to date on flush or close, so moving it would
    ///   carry a length and start cluster the file has already moved past.
    /// - [`Error::OpenedDirAsFile`] if the source is a directory. A directory
    ///   carries a `..` entry naming its parent, which this call does not
    ///   update. Moving directories needs an operation that maintains `..`
    ///   and refuses to move one into its own descendants.
    /// - [`Error::Unsupported`] if the two directories are on different
    ///   volumes. A cluster number only means anything against its own FAT,
    ///   so that has to be a copy, not a move.
    /// - [`Error::FileAlreadyExists`] if `long_name` is taken in the
    ///   destination, compared as described on
    ///   [`Self::create_file_in_dir_lfn`].
    /// - [`Error::NotEnoughSpace`] if the destination directory has no free
    ///   entry slots and cannot be grown -- a full FAT16 root, or a volume
    ///   with no free cluster to extend any other directory with. The source
    ///   is untouched, so the move simply did not happen.
    pub fn move_file_in_dir_lfn<N>(
        &self,
        source_directory: RawDirectory,
        source_name: N,
        dest_directory: RawDirectory,
        long_name: &str,
    ) -> Result<(), Error<D::Error>>
    where
        N: ToShortFileName,
    {
        // Resolved once: it is needed twice, and `ShortFileName` is `Copy`
        // where the caller's type need not be.
        let source_name = source_name
            .to_short_filename()
            .map_err(Error::FilenameError)?;

        let short_alias =
            self.link_file_in_dir_lfn(source_directory, source_name, dest_directory, long_name)?;

        match self.unlink_entry_in_dir(source_directory, source_name) {
            Ok(()) => Ok(()),
            Err(error) => self.settle_failed_unlink(
                source_directory,
                source_name,
                dest_directory,
                short_alias,
                error,
            ),
        }
    }

    /// Finish a move whose source unlink reported `error`, from what the
    /// source directory says now. See [`Self::move_file_in_dir_lfn`].
    fn settle_failed_unlink(
        &self,
        source_directory: RawDirectory,
        source_name: ShortFileName,
        dest_directory: RawDirectory,
        dest_name: ShortFileName,
        error: Error<D::Error>,
    ) -> Result<(), Error<D::Error>> {
        match self.find_directory_entry(source_directory, source_name) {
            // The move did not happen. Put the destination back, so a move
            // that failed is a move that did not happen rather than one the
            // caller is left to finish. If this fails too, both names remain
            // and the caller is where a crash would have put them -- which the
            // returned error, and the documented recovery, already cover.
            Ok(_) => {
                let _ = self.unlink_entry_in_dir(dest_directory, dest_name);
                Err(error)
            }
            // The unlink landed despite the error: the destination is the one
            // name the file has, and taking it away would strand the chain.
            Err(Error::NotFound) => Ok(()),
            // Not knowing is not a reason to risk taking the last name.
            Err(_) => Err(error),
        }
    }

    /// Give an existing file a second name, in this or another directory on
    /// the same volume.
    ///
    /// Writes a long-named directory entry in `dest_directory` pointing at the
    /// cluster chain, size, attributes and timestamps that `source_name`
    /// already has in `source_directory`. No file data is read or copied, and
    /// none of the file's clusters are allocated or freed — the point of the
    /// call is that both names describe one chain. The destination *directory*
    /// may still grow by a cluster to hold the new entry, as it would for any
    /// other file created in it.
    ///
    /// This is half of a move, and the half that leaves behind a state FAT has
    /// no way to keep consistent. **The caller owns the other half.**
    ///
    /// While both names exist they are two entries with their own copies of
    /// the start cluster and the length, and nothing keeps those copies in
    /// step. Until one name is gone, the caller must not, through either name:
    ///
    /// - write, truncate, or otherwise change the file's length. Only the
    ///   entry written through is updated; the other is left describing a file
    ///   that is no longer there.
    /// - delete and reclaim. [`Self::unlink_entry_in_dir`] takes a name away
    ///   without freeing the chain behind it, and is the only correct way to
    ///   retire one of a pair — reclaiming frees clusters the survivor still
    ///   points at.
    ///
    /// [`Self::move_file_in_dir_lfn`] is this call plus that unlink, and is
    /// what almost every caller wants. Take the halves separately only to hold
    /// a second name open deliberately across something else.
    ///
    /// One use is recovery after power loss. A caller that wrote down "my file
    /// starts at cluster C" cannot tell that file from a stranger later on: a
    /// freed chain goes back to the pool and its number is handed to whatever
    /// is written next. A name the caller linked itself and has not yet
    /// retired narrows that gap — but only as far as the rule above is kept.
    /// FAT counts no references, so nothing but the discipline of whoever
    /// mounts the volume holds the pair together: an ordinary delete through
    /// either name frees the shared chain and leaves the other entry pointing
    /// into free space, and no later read can tell that it happened. So a
    /// surviving link is evidence about the chain *under the assumption that
    /// no other implementation has reclaimed through the pair*. Against power
    /// loss with a single owner, that assumption holds. Against a volume also
    /// edited elsewhere it does not, and a caller needing certainty there has
    /// to carry identity of its own — a digest of the contents, say — rather
    /// than infer it from the filesystem.
    ///
    /// The same intermediate state is what a crash inside a move leaves on
    /// disk, so a caller that recovers from those already keeps the rule.
    ///
    /// The source is named rather than passed as a [`DirEntry`] so that this
    /// call can establish three things a bare entry cannot. The entry is read
    /// here, under the same borrow that writes the new name, so it cannot be
    /// a snapshot taken before a write that has not reached the disk yet. It
    /// arrives with the volume it came from, so a source on another volume can
    /// be refused rather than having its cluster number reinterpreted against
    /// the wrong FAT. And it can be checked against the open-file table.
    ///
    /// Fails with:
    ///
    /// - [`Error::NotFound`] if `source_name` is not in `source_directory`.
    /// - [`Error::FileAlreadyOpen`] if the source is open. Its directory entry
    ///   is only brought up to date on flush or close, so linking it here
    ///   would copy a length and start cluster that the file has already moved
    ///   past, and unlinking the original afterwards would strand the data.
    /// - [`Error::OpenedDirAsFile`] if the source is a directory. A directory
    ///   carries a `..` entry naming its parent, which this call does not
    ///   update, so linking one elsewhere would leave that back-pointer aimed
    ///   at the old parent. Moving directories needs an operation that
    ///   maintains `..` and rejects moves into their own descendants.
    /// - [`Error::Unsupported`] if the two directories are on different
    ///   volumes. A cluster number only means anything against its own FAT, so
    ///   this has to be a copy, not a link.
    /// - [`Error::FileAlreadyExists`] if `long_name` is taken in the
    ///   destination, compared as described on
    ///   [`Self::create_file_in_dir_lfn`]. The destination's 8.3 alias is
    ///   derived there too, so it cannot collide.
    /// - [`Error::NotEnoughSpace`] if the destination directory has no free
    ///   entry slots and cannot be grown -- a full FAT16 root, or a volume
    ///   with no free cluster to extend any other directory with. Nothing is
    ///   written, so the file keeps its one name.
    pub fn link_file_in_dir_lfn<N>(
        &self,
        source_directory: RawDirectory,
        source_name: N,
        dest_directory: RawDirectory,
        long_name: &str,
    ) -> Result<ShortFileName, Error<D::Error>>
    where
        N: ToShortFileName,
    {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let source_dir_idx = data.get_dir_by_id(source_directory)?;
        let source_volume_id = data.open_dirs[source_dir_idx].raw_volume;
        let dest_dir_idx = data.get_dir_by_id(dest_directory)?;
        let dest_volume_id = data.open_dirs[dest_dir_idx].raw_volume;

        // A cluster number is only meaningful against the FAT it was allocated
        // from. Linking across volumes would point the new name at whatever
        // happens to live at that number on the destination, and a later
        // truncate or delete would then edit a chain nobody meant to touch.
        if source_volume_id != dest_volume_id {
            return Err(Error::Unsupported);
        }
        let volume_idx = data.get_volume_by_id(dest_volume_id)?;

        let source_sfn = source_name
            .to_short_filename()
            .map_err(Error::FilenameError)?;

        // Read the source entry now, rather than trusting one the caller
        // captured earlier: this is what makes the checks below meaningful.
        let source = match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.find_directory_entry(
                &mut data.block_cache,
                &data.open_dirs[source_dir_idx],
                &source_sfn,
            )?,
        };

        if source.attributes.is_directory() {
            return Err(Error::OpenedDirAsFile);
        }

        if data.file_is_open(source_volume_id, &source) {
            return Err(Error::FileAlreadyOpen);
        }

        data.check_name_is_free(volume_idx, dest_dir_idx, long_name)?;
        let short_alias = match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.generate_short_alias(
                &mut data.block_cache,
                &data.open_dirs[dest_dir_idx],
                long_name,
            )?,
        };

        let cluster = data.open_dirs[dest_dir_idx].cluster;
        match &mut data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.write_linked_directory_entry_lfn(
                &mut data.block_cache,
                cluster,
                long_name,
                short_alias,
                &source,
            )?,
        };
        // Handed back so a move can undo itself without deriving it again.
        Ok(short_alias)
    }

    /// Move a file to another 8.3 name, in this or another directory on the
    /// same volume, as a plain short entry with no long name beside it.
    ///
    /// [`Self::move_file_in_dir_lfn`] with the destination named the way the
    /// source is, by `ShortFileName`. The long-name variant derives an alias
    /// for whatever it is given, so a name that already fits 8.3 would still
    /// land under `NAME~1.EXT`, and a caller that finds its files by short
    /// name would lose track of them. Cache files called `BOOK.BIN` and
    /// `S000.BIN` are that caller.
    ///
    /// Everything else is the long-name move's contract, including what a
    /// failed source unlink returns once the source has been looked for
    /// again, the state a crash between the two writes leaves and the
    /// recovery for it: unlink
    /// the name you do not want with [`Self::unlink_entry_in_dir`], and do not
    /// truncate through either name. Fails as the long-name move does, with
    /// [`Error::FileAlreadyExists`] when `dest_name` is already answered to in
    /// the destination by any entry's long or short name.
    pub fn move_file_in_dir<N, M>(
        &self,
        source_directory: RawDirectory,
        source_name: N,
        dest_directory: RawDirectory,
        dest_name: M,
    ) -> Result<(), Error<D::Error>>
    where
        N: ToShortFileName,
        M: ToShortFileName,
    {
        let source_name = source_name
            .to_short_filename()
            .map_err(Error::FilenameError)?;
        let dest_name = dest_name
            .to_short_filename()
            .map_err(Error::FilenameError)?;

        self.link_file_in_dir(source_directory, source_name, dest_directory, dest_name)?;

        match self.unlink_entry_in_dir(source_directory, source_name) {
            Ok(()) => Ok(()),
            // As the long-name move, including looking again before undoing.
            Err(error) => self.settle_failed_unlink(
                source_directory,
                source_name,
                dest_directory,
                dest_name,
                error,
            ),
        }
    }

    /// Give an existing file a second 8.3 name, in this or another directory
    /// on the same volume, as a plain short entry.
    ///
    /// The short-named half of [`Self::move_file_in_dir`], under the contract
    /// of [`Self::link_file_in_dir_lfn`]: both names describe one chain, FAT
    /// keeps no count of that, and the caller owns taking one name away again
    /// with [`Self::unlink_entry_in_dir`]. Refuses what the long-name link
    /// refuses. `dest_name` is checked against the destination's whole
    /// namespace, long names included, the way a created name is.
    pub fn link_file_in_dir<N, M>(
        &self,
        source_directory: RawDirectory,
        source_name: N,
        dest_directory: RawDirectory,
        dest_name: M,
    ) -> Result<(), Error<D::Error>>
    where
        N: ToShortFileName,
        M: ToShortFileName,
    {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let source_dir_idx = data.get_dir_by_id(source_directory)?;
        let source_volume_id = data.open_dirs[source_dir_idx].raw_volume;
        let dest_dir_idx = data.get_dir_by_id(dest_directory)?;
        let dest_volume_id = data.open_dirs[dest_dir_idx].raw_volume;

        // See `link_file_in_dir_lfn`: a cluster number means nothing against
        // another volume's FAT.
        if source_volume_id != dest_volume_id {
            return Err(Error::Unsupported);
        }
        let volume_idx = data.get_volume_by_id(dest_volume_id)?;

        let source_sfn = source_name
            .to_short_filename()
            .map_err(Error::FilenameError)?;
        let dest_sfn = dest_name
            .to_short_filename()
            .map_err(Error::FilenameError)?;

        let source = match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.find_directory_entry(
                &mut data.block_cache,
                &data.open_dirs[source_dir_idx],
                &source_sfn,
            )?,
        };

        if source.attributes.is_directory() {
            return Err(Error::OpenedDirAsFile);
        }

        if data.file_is_open(source_volume_id, &source) {
            return Err(Error::FileAlreadyOpen);
        }

        // One namespace across long and short names, as for a created file,
        // so the check takes the name spelled out. An 8.3 name is at most
        // twelve characters and always fits.
        let mut spelled = heapless::String::<12>::new();
        {
            use core::fmt::Write as _;
            let _ = write!(spelled, "{}", dest_sfn);
        }
        data.check_name_is_free(volume_idx, dest_dir_idx, spelled.as_str())?;

        let cluster = data.open_dirs[dest_dir_idx].cluster;
        match &mut data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                fat.write_linked_directory_entry(
                    &mut data.block_cache,
                    cluster,
                    dest_sfn,
                    &source,
                )?;
            }
        }
        Ok(())
    }

    /// Move a set of files to another directory on the same volume, each
    /// keeping its 8.3 name: [`Self::move_file_in_dir`] for up to
    /// [`MAX_MOVE_BATCH`] names, in a fixed number of directory walks rather
    /// than six per name.
    ///
    /// One walk of the source finds every name, one of the destination checks
    /// its whole namespace for all of them, one more of the destination
    /// writes the new entries into free slots, and a last walk of the source
    /// unlinks the old ones. Writes go two per destination block filled and
    /// one per source block touched, so a batch whose entries share a block
    /// costs three writes, where a single move costs three per name.
    ///
    /// Every new entry is written before any source is unlinked, so a crash
    /// or an error leaves each name under its old name, its new name, or both
    /// on its one chain, and none under neither. That holds for a sector the
    /// card took only part of, too: each destination block is written first
    /// with its new entries whole but marked free, then once more to unmark
    /// them, so a reader of a torn sector sees a free slot or a whole entry
    /// and not a name over another file's cluster. [`Self::move_file_in_dir`]
    /// writes its one entry the same way. That is the state a cut
    /// [`Self::move_file_in_dir`] leaves, recovered the same way: unlink the
    /// name you do not want with [`Self::unlink_entry_in_dir`]. Unlike the
    /// single move, a failed batch does not undo its links, because a caller
    /// recovering from crashes recovers from this too.
    ///
    /// Returns what became of each name, in order: [`MoveFate::NotFound`]
    /// when the source does not hold it, [`MoveFate::AlreadyExists`] when the
    /// destination already answers to it by any long or short name (the
    /// source is left alone), and [`MoveFate::Moved`] otherwise. These are
    /// the outcomes the single move reports as errors, in the same order of
    /// precedence.
    ///
    /// Fails, before writing anything, with:
    ///
    /// - [`Error::Unsupported`] if `names` holds more than [`MAX_MOVE_BATCH`]
    ///   names or one name twice, or the directories are on different
    ///   volumes.
    /// - [`Error::OpenedDirAsFile`] or [`Error::FileAlreadyOpen`] if any name
    ///   found is a directory or an open file, as for the single move.
    ///
    /// Fails part way, under the recovery above, with [`Error::NotEnoughSpace`]
    /// if the destination fills and cannot grow, or with a device error.
    pub fn move_files_in_dir<N>(
        &self,
        source_directory: RawDirectory,
        dest_directory: RawDirectory,
        names: &[N],
    ) -> Result<Vec<MoveFate, MAX_MOVE_BATCH>, Error<D::Error>>
    where
        N: ToShortFileName + Clone,
    {
        if names.len() > MAX_MOVE_BATCH {
            return Err(Error::Unsupported);
        }
        let mut sfns = Vec::<ShortFileName, MAX_MOVE_BATCH>::new();
        for name in names {
            let sfn = name
                .clone()
                .to_short_filename()
                .map_err(Error::FilenameError)?;
            if sfns.contains(&sfn) {
                return Err(Error::Unsupported);
            }
            // Fits: the length was checked above.
            let _ = sfns.push(sfn);
        }

        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let source_dir_idx = data.get_dir_by_id(source_directory)?;
        let source_volume_id = data.open_dirs[source_dir_idx].raw_volume;
        let dest_dir_idx = data.get_dir_by_id(dest_directory)?;
        let dest_volume_id = data.open_dirs[dest_dir_idx].raw_volume;
        // See `link_file_in_dir_lfn`.
        if source_volume_id != dest_volume_id {
            return Err(Error::Unsupported);
        }
        let volume_idx = data.get_volume_by_id(dest_volume_id)?;

        // Each source as it is now, first match by name, as
        // `find_directory_entry` resolves it.
        let mut found: [Option<DirEntry>; MAX_MOVE_BATCH] = [const { None }; MAX_MOVE_BATCH];
        let mut missing = sfns.len();
        match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.iterate_dir(
                &mut data.block_cache,
                &data.open_dirs[source_dir_idx],
                |de| {
                    for (name, slot) in sfns.iter().zip(found.iter_mut()) {
                        if slot.is_none() && de.name == *name {
                            *slot = Some(de.clone());
                            missing -= 1;
                        }
                    }
                    if missing == 0 {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                },
            )?,
        }
        for source in found.iter().flatten() {
            if source.attributes.is_directory() {
                return Err(Error::OpenedDirAsFile);
            }
            if data.file_is_open(source_volume_id, source) {
                return Err(Error::FileAlreadyOpen);
            }
        }

        let mut taken = [false; MAX_MOVE_BATCH];
        match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.names_taken(
                &mut data.block_cache,
                &data.open_dirs[dest_dir_idx],
                &sfns,
                &mut taken,
            )?,
        }

        let mut fates = Vec::<MoveFate, MAX_MOVE_BATCH>::new();
        for (source, taken) in found.iter_mut().zip(taken).take(sfns.len()) {
            let fate = match (source.is_some(), taken) {
                (false, _) => MoveFate::NotFound,
                (true, true) => MoveFate::AlreadyExists,
                (true, false) => MoveFate::Moved,
            };
            if fate != MoveFate::Moved {
                // Left out of both writing walks.
                *source = None;
            }
            let _ = fates.push(fate);
        }

        let cluster = data.open_dirs[dest_dir_idx].cluster;
        match &mut data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                fat.write_linked_directory_entries(&mut data.block_cache, cluster, &sfns, &found)?;
                fat.unlink_directory_entries(
                    &mut data.block_cache,
                    &data.open_dirs[source_dir_idx],
                    &found,
                )?;
            }
        }
        Ok(fates)
    }

    /// The volume an open directory belongs to.
    ///
    /// For an operation that is really the volume's -- freeing a cluster,
    /// following a chain -- reached from the directory handle a caller
    /// already has. Saves threading a `RawVolume` alongside every directory
    /// through code that only ever works on one volume.
    ///
    /// Crate-internal, and the reason is the type it returns. [`RawVolume`]
    /// tells its holder not to drop it and to close it when finished,
    /// because ordinarily one exists only where a volume was opened. This
    /// opens nothing -- it reads back the handle the directory is already
    /// standing on -- so a caller following that advice would close a volume
    /// it does not own, out from under the directory it got it from. The
    /// public way to reach these operations is
    /// [`Directory::next_cluster_in_chain`] and [`Directory::free_cluster`],
    /// which take no handle and hand none out.
    pub(crate) fn volume_of_dir(
        &self,
        directory: RawDirectory,
    ) -> Result<RawVolume, Error<D::Error>> {
        let data = self.data.try_borrow().map_err(|_| Error::LockError)?;
        let dir_idx = data.get_dir_by_id(directory)?;
        Ok(data.open_dirs[dir_idx].raw_volume)
    }

    /// The cluster following `cluster` in its chain, or `None` at the end.
    ///
    /// For a caller that means to free a chain and must survive being
    /// interrupted while doing it. Freeing destroys the links, so every
    /// cluster to be freed has to be discovered -- and recorded somewhere
    /// durable -- before the first entry is cleared. Walking back into a
    /// `Ok(Some(c))` means `c` is a data cluster on this volume, so a caller
    /// walking a chain into a journal can record what it is given without
    /// re-examining it. The two ways that can fail are kept apart:
    ///
    /// - [`Error::UnterminatedFatChain`] -- the entry is free. Someone has
    ///   already taken this chain apart, and what followed is unknowable.
    ///   Reported the same way on FAT16 and FAT32, which disagree about how
    ///   a free entry reads.
    /// - [`Error::BadCluster`] -- the cluster asked about, or the successor
    ///   found, is not a cluster on this volume. A number out of a journal
    ///   that no longer matches the card looks exactly like this, and is
    ///   refused here rather than turned into a read of whatever lies at
    ///   that offset.
    pub fn next_cluster_in_chain(
        &self,
        volume: RawVolume,
        cluster: ClusterId,
    ) -> Result<Option<ClusterId>, Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();
        let volume_idx = data.get_volume_by_id(volume)?;
        match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                // Checked before the walk, not only after it: the FAT
                // location is computed arithmetically from the number, and
                // the walker panics outright above a quarter of `u32::MAX`.
                if !fat.is_data_cluster(cluster) {
                    return Err(Error::BadCluster);
                }
                match fat.next_cluster(&mut data.block_cache, cluster) {
                    // A free entry. FAT32 already calls this an unterminated
                    // chain; FAT16 hands back cluster zero, which is not a
                    // cluster, and a caller that recorded it would wedge
                    // later trying to free it.
                    Ok(next) if next == ClusterId::EMPTY => Err(Error::UnterminatedFatChain),
                    Ok(next) if !fat.is_data_cluster(next) => Err(Error::BadCluster),
                    Ok(next) => Ok(Some(next)),
                    Err(Error::EndOfFile) => Ok(None),
                    Err(e) => Err(e),
                }
            }
        }
    }

    /// Marks one cluster free, whether or not it already was.
    ///
    /// Idempotent on purpose. A reclaim that names its clusters in advance
    /// and frees them one at a time can be interrupted at any point, and the
    /// only way to finish it afterwards is to run it again from a recorded
    /// list -- which necessarily re-frees whatever the previous attempt
    /// reached. Refuses the reserved entries and anything past the end of the
    /// volume, since writing those corrupts the FAT for every other file.
    ///
    /// The FAT itself is the record; the free-cluster *count* is not
    /// crash-atomic with it. A reset between freeing an entry and that count
    /// reaching FSInfo leaves the persisted count low, and a replay then
    /// finds the cluster already free and does not count it again. The error
    /// is pessimistic -- the volume believes it has less room than it does --
    /// and allocation scans the FAT rather than trusting the count, so the
    /// space is still found. Left that way deliberately: making the count
    /// atomic with the entry needs its own transaction, which is the problem
    /// this primitive exists to be a building block for.
    pub fn free_cluster(
        &self,
        volume: RawVolume,
        cluster: ClusterId,
    ) -> Result<(), Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();
        let volume_idx = data.get_volume_by_id(volume)?;
        match &mut data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                data.checkpoints.clear();
                fat.free_one_cluster(&mut data.block_cache, cluster)?;
            }
        }
        Ok(())
    }

    /// Delete a closed file or empty directory and free its cluster chain.
    /// Standard upstream semantics: the data is no longer referenced after
    /// the entry disappears. For a second name of a shared chain, use
    /// [`Self::unlink_entry_in_dir`] instead.
    pub fn delete_entry_in_dir<N>(
        &self,
        directory: RawDirectory,
        name: N,
    ) -> Result<(), Error<D::Error>>
    where
        N: ToShortFileName,
    {
        self.remove_entry_in_dir(directory, name, true)
    }

    /// Remove one name without freeing the cluster chain behind it.
    /// For transactional moves and durable, separately journaled reclamation;
    /// normal deletion must use [`Self::delete_entry_in_dir`].
    pub fn unlink_entry_in_dir<N>(
        &self,
        directory: RawDirectory,
        name: N,
    ) -> Result<(), Error<D::Error>>
    where
        N: ToShortFileName,
    {
        self.remove_entry_in_dir(directory, name, false)
    }

    fn remove_entry_in_dir<N>(
        &self,
        directory: RawDirectory,
        name: N,
        reclaim: bool,
    ) -> Result<(), Error<D::Error>>
    where
        N: ToShortFileName,
    {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let dir_idx = data.get_dir_by_id(directory)?;
        let parent_dir_info = &data.open_dirs[dir_idx];
        let volume_idx = data.get_volume_by_id(parent_dir_info.raw_volume)?;
        let sfn = name.to_short_filename().map_err(Error::FilenameError)?;

        let dir_entry = match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                fat.find_directory_entry(&mut data.block_cache, parent_dir_info, &sfn)
            }
        }?;

        if dir_entry.attributes.is_directory() {
            // Find the directory to be deleted, so that we can check its contents.
            if data
                .open_dirs
                .iter()
                .any(|dir_info| dir_info.cluster == dir_entry.cluster)
            {
                // Subdirectory is already open.
                return Err(Error::DirAlreadyOpen);
            }
            // The subdirectory isn't yet open. Open it in order to be able to list it.
            let raw_directory = RawDirectory(data.id_generator.generate());
            let dir_info = DirectoryInfo {
                raw_directory,
                raw_volume: data.open_volumes[volume_idx].raw_volume,
                cluster: dir_entry.cluster,
            };
            // Can only delete directories that are already empty.
            let mut count = 0;
            // Equivalent to `self.iterate_dir(raw_dir, |_| count += 1)?;`, without locking again.
            match &data.open_volumes[volume_idx].volume_type {
                VolumeType::Fat(fat) => {
                    fat.iterate_dir(&mut data.block_cache, &dir_info, |de| {
                        // Hide all the LFN directory entries
                        if !de.attributes.is_lfn()
                            && de.name != ShortFileName::this_dir()
                            && de.name != ShortFileName::parent_dir()
                        {
                            count += 1;
                        }
                        ControlFlow::Continue(())
                    })?;
                }
            }
            if count != 0 {
                return Err(Error::DeleteNonEmptyDir);
            }
        } else if data.file_is_open(parent_dir_info.raw_volume, &dir_entry) {
            return Err(Error::FileAlreadyOpen);
        }

        let volume_idx = data.get_volume_by_id(parent_dir_info.raw_volume)?;
        match &mut data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                if reclaim && !fat.is_chain_start(dir_entry.cluster) {
                    return Err(Error::BadCluster);
                }
                fat.delete_directory_entry(&mut data.block_cache, parent_dir_info, &sfn)?;
                if reclaim {
                    // Unlink before freeing. Power loss can leak storage, not
                    // strand a still-listed file with freed data clusters.
                    data.checkpoints.clear();
                    fat.free_cluster_chain(&mut data.block_cache, dir_entry.cluster)?;
                }
            }
        }

        Ok(())
    }

    /// Get the volume label
    ///
    /// Will look in the filesystem metadata for a volume label, and if
    /// nothing is found, will search the root directory for a volume label.
    pub fn get_root_volume_label(
        &self,
        raw_volume: RawVolume,
    ) -> Result<Option<crate::VolumeName>, Error<D::Error>> {
        debug!("Reading volume label for {:?}", raw_volume);
        // prefer the one in the BPB - it's easier to get
        let data = self.data.try_borrow().map_err(|_| Error::LockError)?;
        let volume_idx = data.get_volume_by_id(raw_volume)?;
        match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                if !fat.name.name().is_empty() {
                    debug!(
                        "Got volume label {:?} for {:?} from BPB",
                        fat.name, raw_volume
                    );
                    return Ok(Some(fat.name.clone()));
                }
            }
        }
        drop(data);

        // Nothing in the BPB, let's do it the slow way
        let root_dir = self.open_root_dir(raw_volume)?.to_directory(self);
        let mut maybe_volume_name = None;
        root_dir.iterate_dir(|de| {
            if maybe_volume_name.is_none()
                && de.attributes == Attributes::create_from_fat(Attributes::VOLUME)
            {
                maybe_volume_name = Some(unsafe { de.name.to_volume_label() });
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })?;

        debug!(
            "Got volume label {:?} for {:?} from root",
            maybe_volume_name, raw_volume
        );

        Ok(maybe_volume_name)
    }

    /// Read from an open file.
    ///
    /// We read as many bytes as we can, stopping at either the length of
    /// `buffer`, or the end of the file.
    ///
    /// The number of bytes written to `buffer` is returned on success,
    /// otherwise you get an error and you should not rely on either the
    /// current seek position or the contents of `buffer`.
    pub fn read(&self, file: RawFile, buffer: &mut [u8]) -> Result<usize, Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let file_idx = data.get_file_by_id(file)?;
        let volume_idx = data.get_volume_by_id(data.open_files[file_idx].raw_volume)?;

        // Calculate which file block the current offset lies within
        // While there is more to read, read the block and copy in to the buffer.
        // If we need to find the next cluster, walk the FAT.
        let mut space = buffer.len();
        let mut read = 0;
        while space > 0 && !data.open_files[file_idx].eof() {
            let mut current_cluster = data.open_files[file_idx].current_cluster;
            let (block_idx, block_offset, block_avail) = data.find_data_on_disk(
                volume_idx,
                file_idx,
                &mut current_cluster,
                data.open_files[file_idx].current_offset,
            )?;
            data.open_files[file_idx].current_cluster = current_cluster;
            trace!("Reading file ID {:?}", file);
            let block = data
                .block_cache
                .read(block_idx)
                .map_err(Error::DeviceError)?;
            let to_copy = block_avail
                .min(space)
                .min(data.open_files[file_idx].left() as usize);
            assert!(to_copy != 0);
            buffer[read..read + to_copy]
                .copy_from_slice(&block[block_offset..block_offset + to_copy]);
            read += to_copy;
            space -= to_copy;
            data.open_files[file_idx]
                .seek_from_current(to_copy as i32)
                .unwrap();
        }
        Ok(read)
    }

    /// Read whole blocks of an open file straight into `blocks`.
    ///
    /// [`Self::read`] goes through the block cache, so however large
    /// its buffer it asks the device for one block at a time, and on an SPI
    /// card each of those is a command and a wait for the data token as well
    /// as the block. This asks for each run of blocks that lie together on
    /// the disk -- the rest of the current cluster, at most -- in one call,
    /// which a device can answer with a single multi-block read.
    ///
    /// The file's position must be on a block boundary, or this refuses with
    /// [`Error::InvalidOffset`] and reads nothing. Returns how many bytes of
    /// the file were read: every block given is filled, and the last one
    /// holds whatever the disk has past the end of the file, which is not
    /// part of it. Fewer bytes than `blocks` can hold means the end of the
    /// file.
    ///
    /// Bypassing the cache is safe because nothing is ever left in it
    /// unwritten: [`BlockCache::write_back`] follows every modification
    /// within the same operation.
    pub fn read_blocks(
        &self,
        file: RawFile,
        blocks: &mut [Block],
    ) -> Result<usize, Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let file_idx = data.get_file_by_id(file)?;
        let volume_idx = data.get_volume_by_id(data.open_files[file_idx].raw_volume)?;
        if data.open_files[file_idx].current_offset % Block::LEN_U32 != 0 {
            return Err(Error::InvalidOffset);
        }
        let bytes_per_cluster = match &data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.bytes_per_cluster(),
        };

        let mut filled = 0;
        let mut read = 0;
        while filled < blocks.len() && !data.open_files[file_idx].eof() {
            let mut current_cluster = data.open_files[file_idx].current_cluster;
            let offset = data.open_files[file_idx].current_offset;
            let (block_idx, _, _) =
                data.find_data_on_disk(volume_idx, file_idx, &mut current_cluster, offset)?;
            data.open_files[file_idx].current_cluster = current_cluster;
            let left_in_cluster =
                ((bytes_per_cluster - (offset - current_cluster.0)) / Block::LEN_U32) as usize;
            let left_in_file = data.open_files[file_idx].left() as usize;
            let run = (blocks.len() - filled)
                .min(left_in_cluster)
                .min(left_in_file.div_ceil(Block::LEN));
            trace!("Reading {} blocks of file ID {:?}", run, file);
            data.block_cache
                .read_past(&mut blocks[filled..filled + run], block_idx)
                .map_err(Error::DeviceError)?;
            let bytes = (run * Block::LEN).min(left_in_file);
            filled += run;
            read += bytes;
            data.open_files[file_idx]
                .seek_from_current(bytes as i32)
                .unwrap();
        }
        Ok(read)
    }

    /// Write to a open file.
    ///
    /// Endeavours to write the entire contents of the slice, stopping only if
    /// there is an error reading from or writing to the disk, or if the
    /// volume runs out of space.
    ///
    /// If you get an error, then you cannot be sure how much of `buffer` was
    /// successfully written, nor can you rely on the current seek position.
    pub fn write(&self, file: RawFile, buffer: &[u8]) -> Result<(), Error<D::Error>> {
        #[cfg(feature = "defmt-log")]
        debug!("write(file={:?}, buffer={:x}", file, buffer);

        #[cfg(feature = "log")]
        debug!("write(file={:?}, buffer={:x?}", file, buffer);

        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        // Clone this so we can touch our other structures. Need to ensure we
        // write it back at the end.
        let file_idx = data.get_file_by_id(file)?;
        let volume_idx = data.get_volume_by_id(data.open_files[file_idx].raw_volume)?;

        if data.open_files[file_idx].mode == Mode::ReadOnly {
            return Err(Error::ReadOnly);
        }

        data.open_files[file_idx].dirty = true;

        if data.open_files[file_idx].entry.cluster.0 < fat::RESERVED_ENTRIES {
            // file doesn't have a valid allocated cluster (possible zero-length file), allocate one
            data.open_files[file_idx].entry.cluster =
                match data.open_volumes[volume_idx].volume_type {
                    VolumeType::Fat(ref mut fat) => {
                        fat.alloc_cluster(&mut data.block_cache, None, false)?
                    }
                };
            debug!(
                "Alloc first cluster {:?}",
                data.open_files[file_idx].entry.cluster
            );
        }

        // Clone this so we can touch our other structures.
        let volume_idx = data.get_volume_by_id(data.open_files[file_idx].raw_volume)?;

        if (data.open_files[file_idx].current_cluster.1) < data.open_files[file_idx].entry.cluster {
            debug!("Rewinding to start");
            data.open_files[file_idx].current_cluster =
                (0, data.open_files[file_idx].entry.cluster);
        }
        let bytes_until_max =
            usize::try_from(MAX_FILE_SIZE - data.open_files[file_idx].current_offset)
                .map_err(|_| Error::ConversionError)?;
        let bytes_to_write = core::cmp::min(buffer.len(), bytes_until_max);
        let mut written = 0;

        while written < bytes_to_write {
            let mut current_cluster = data.open_files[file_idx].current_cluster;
            debug!(
                "Have written bytes {}/{}, finding cluster {:?}",
                written, bytes_to_write, current_cluster
            );
            let current_offset = data.open_files[file_idx].current_offset;
            let (block_idx, block_offset, block_avail) = match data.find_data_on_disk(
                volume_idx,
                file_idx,
                &mut current_cluster,
                current_offset,
            ) {
                Ok(vars) => {
                    debug!(
                        "Found block_idx={:?}, block_offset={:?}, block_avail={}",
                        vars.0, vars.1, vars.2
                    );
                    vars
                }
                Err(Error::EndOfFile) => {
                    debug!("Extending file");
                    match data.open_volumes[volume_idx].volume_type {
                        VolumeType::Fat(ref mut fat) => {
                            // Only actually running out of clusters is a full
                            // disk. A FAT or device error on the way to that
                            // answer says nothing about free space, and a
                            // caller told "full" reasonably starts deleting
                            // things to make room.
                            if let Err(error) = fat.alloc_cluster(
                                &mut data.block_cache,
                                Some(current_cluster.1),
                                false,
                            ) {
                                return Err(match error {
                                    Error::NotEnoughSpace => Error::DiskFull,
                                    error => error,
                                });
                            }
                            debug!("Allocated new FAT cluster, finding offsets...");
                            let new_offset = data
                                .find_data_on_disk(
                                    volume_idx,
                                    file_idx,
                                    &mut current_cluster,
                                    data.open_files[file_idx].current_offset,
                                )
                                .map_err(|error| match error {
                                    Error::NotEnoughSpace => Error::AllocationError,
                                    error => error,
                                })?;
                            debug!("New offset {:?}", new_offset);
                            new_offset
                        }
                    }
                }
                Err(e) => return Err(e),
            };
            let to_copy = core::cmp::min(block_avail, bytes_to_write - written);
            let block = if (block_offset == 0) && (to_copy == block_avail) {
                // we're replacing the whole Block, so the previous contents
                // are irrelevant
                data.block_cache.blank_mut(block_idx)
            } else {
                debug!("Reading for partial block write");
                data.block_cache
                    .read_mut(block_idx)
                    .map_err(Error::DeviceError)?
            };
            block[block_offset..block_offset + to_copy]
                .copy_from_slice(&buffer[written..written + to_copy]);
            debug!("Writing block {:?}", block_idx);
            data.block_cache.write_back()?;
            written += to_copy;
            data.open_files[file_idx].current_cluster = current_cluster;

            let to_copy = to_copy as u32;
            let new_offset = data.open_files[file_idx].current_offset + to_copy;
            if new_offset > data.open_files[file_idx].entry.size {
                // We made it longer
                data.open_files[file_idx].update_length(new_offset);
            }
            data.open_files[file_idx]
                .seek_from_start(new_offset)
                .unwrap();
            // Entry update deferred to file close, for performance.
        }
        data.open_files[file_idx].entry.attributes.set_archive(true);
        data.open_files[file_idx].entry.mtime = self.time_source.get_timestamp();
        Ok(())
    }

    /// Close a file with the given raw file handle.
    ///
    /// Attempts to flush the file before closing, if necessary. If the flush
    /// fails, the file is closed anyway and the resulting error is returned.
    ///
    /// This is important as it causes the file metadata to be updated in the
    /// file's directory entry. Simply dropping the `RawFile` would leak
    /// internal resources and cause that metadata to be wrong.
    pub fn close_file(&self, file: RawFile) -> Result<(), Error<D::Error>> {
        let flush_result = self.flush_file(file);
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let file_idx = data.get_file_by_id(file)?;
        data.checkpoints.clear_file(file);
        data.open_files.swap_remove(file_idx);
        flush_result
    }

    /// Flush (update the entry) for a file with the given raw file handle.
    pub fn flush_file(&self, file: RawFile) -> Result<(), Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        let file_id = data.get_file_by_id(file)?;

        if data.open_files[file_id].dirty {
            let volume_idx = data.get_volume_by_id(data.open_files[file_id].raw_volume)?;
            match &mut data.open_volumes[volume_idx].volume_type {
                VolumeType::Fat(fat) => {
                    debug!("Updating FAT info sector");
                    fat.update_info_sector(&mut data.block_cache)?;
                    debug!("Updating dir entry {:?}", data.open_files[file_id].entry);
                    if data.open_files[file_id].entry.size != 0 {
                        // If you have a length, you must have a cluster
                        assert!(data.open_files[file_id].entry.cluster.0 != 0);
                    }
                    fat.write_entry_to_disk(
                        &mut data.block_cache,
                        &data.open_files[file_id].entry,
                    )?;
                }
            };
        }
        Ok(())
    }

    /// Check if any files or folders are open.
    pub fn has_open_handles(&self) -> bool {
        let data = self.data.borrow();
        !(data.open_dirs.is_empty() && data.open_files.is_empty())
    }

    /// Consume self and return BlockDevice and TimeSource
    pub fn free(self) -> (D, T) {
        let data = self.data.into_inner();
        (data.block_cache.free(), self.time_source)
    }

    /// Check if a file is at End Of File.
    ///
    /// A file is at End of File if the seek position is equal to the length
    /// of the file. This means any reads will fail with an End of File
    /// error, and any writes will append to the file.
    pub fn file_eof(&self, file: RawFile) -> Result<bool, Error<D::Error>> {
        let data = self.data.try_borrow().map_err(|_| Error::LockError)?;
        let file_idx = data.get_file_by_id(file)?;
        Ok(data.open_files[file_idx].eof())
    }

    /// Seek a file with an offset from the start of the file.
    ///
    /// The file seek position will end up equal to the offset given.
    ///
    /// Note that the offset is only a `u32`, therefore we can only handle
    /// files up to 4 GiB in size.
    pub fn file_seek_from_start(&self, file: RawFile, offset: u32) -> Result<(), Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let file_idx = data.get_file_by_id(file)?;
        data.open_files[file_idx]
            .seek_from_start(offset)
            .map_err(|_| Error::InvalidOffset)?;
        Ok(())
    }

    /// Seek a file with an offset from the current position.
    ///
    /// The file seek position will be adjusted by the amount given.
    ///
    /// Note that the offset is only a `i32`, therefore we can only handle
    /// seeks that are up to 2 GiB before or after the current position. If
    /// this is a problem, seek in multiple steps.
    pub fn file_seek_from_current(
        &self,
        file: RawFile,
        offset: i32,
    ) -> Result<(), Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let file_idx = data.get_file_by_id(file)?;
        data.open_files[file_idx]
            .seek_from_current(offset)
            .map_err(|_| Error::InvalidOffset)?;
        Ok(())
    }

    /// Seek a file with an offset back from the end of the file.
    ///
    /// The file seek position will set to the file length, minus the amount
    /// given.
    ///
    /// Note that the offset is only a `u32`, therefore we can only handle
    /// files up to 4 GiB in size.
    pub fn file_seek_from_end(&self, file: RawFile, offset: u32) -> Result<(), Error<D::Error>> {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let file_idx = data.get_file_by_id(file)?;
        data.open_files[file_idx]
            .seek_from_end(offset)
            .map_err(|_| Error::InvalidOffset)?;
        Ok(())
    }

    /// Get the length of a file
    ///
    /// Note that the file length is only a `u32`, therefore we can only
    /// handle files up to 4 GiB in size.
    pub fn file_length(&self, file: RawFile) -> Result<u32, Error<D::Error>> {
        let data = self.data.try_borrow().map_err(|_| Error::LockError)?;
        let file_idx = data.get_file_by_id(file)?;
        Ok(data.open_files[file_idx].length())
    }

    /// Get the current offset of a file
    ///
    /// Note that the file offset is only a `u32`, therefore we can only
    /// handle files up to 4 GiB in size.
    pub fn file_offset(&self, file: RawFile) -> Result<u32, Error<D::Error>> {
        let data = self.data.try_borrow().map_err(|_| Error::LockError)?;
        let file_idx = data.get_file_by_id(file)?;
        Ok(data.open_files[file_idx].current_offset)
    }

    /// Create a directory in a given directory, with the given short name.
    ///
    /// The directory will be empty (apart from any mandatory entries, such as
    /// the the `.` and `..` entries on FAT filesystems).
    pub fn make_dir_in_dir<N>(
        &self,
        directory: RawDirectory,
        name: N,
    ) -> Result<(), Error<D::Error>>
    where
        N: ToShortFileName,
    {
        let mut data = self.data.try_borrow_mut().map_err(|_| Error::LockError)?;
        let data = data.deref_mut();

        // This check is load-bearing - we do an unchecked push later.
        if data.open_dirs.is_full() {
            return Err(Error::TooManyOpenDirs);
        }

        let parent_directory_idx = data.get_dir_by_id(directory)?;
        let parent_directory_info = &data.open_dirs[parent_directory_idx];
        let volume_id = data.open_dirs[parent_directory_idx].raw_volume;
        let volume_idx = data.get_volume_by_id(volume_id)?;
        let volume_info = &data.open_volumes[volume_idx];
        let sfn = name.to_short_filename().map_err(Error::FilenameError)?;

        debug!("Creating directory '{}'", sfn);
        debug!(
            "Parent dir is in cluster {:?}",
            parent_directory_info.cluster
        );

        // Does an entry exist with this name?
        let maybe_dir_entry = match &volume_info.volume_type {
            VolumeType::Fat(fat) => {
                fat.find_directory_entry(&mut data.block_cache, parent_directory_info, &sfn)
            }
        };

        match maybe_dir_entry {
            Ok(entry) if entry.attributes.is_directory() => {
                return Err(Error::DirAlreadyExists);
            }
            Ok(_entry) => {
                return Err(Error::FileAlreadyExists);
            }
            Err(Error::NotFound) => {
                // perfect, let's make it
            }
            Err(e) => {
                // Some other error - tell them about it
                return Err(e);
            }
        };

        let att = Attributes::create_from_fat(Attributes::DIRECTORY);

        // Need mutable access for this
        match &mut data.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                debug!("Making dir entry");
                fat.make_dir(
                    &mut data.block_cache,
                    &self.time_source,
                    parent_directory_info,
                    sfn,
                    None,
                    att,
                )?;
            }
        };

        Ok(())
    }
}

/// The mutable data the VolumeManager needs to hold
///
/// Kept separate so its easier to wrap it in a RefCell
#[derive(Debug)]

struct VolumeManagerData<
    D,
    const MAX_DIRS: usize = 4,
    const MAX_FILES: usize = 4,
    const MAX_VOLUMES: usize = 1,
> where
    D: BlockDevice,
{
    id_generator: HandleGenerator,
    block_cache: BlockCache<D>,
    checkpoints: SeekCheckpoints,
    open_volumes: Vec<VolumeInfo, MAX_VOLUMES>,
    open_dirs: Vec<DirectoryInfo, MAX_DIRS>,
    open_files: Vec<FileInfo, MAX_FILES>,
}

impl<D, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    VolumeManagerData<D, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: BlockDevice,
    <D as BlockDevice>::Error: core::error::Error,
{
    /// Check if a file is open
    ///
    /// Returns `true` if it's open, `false`, otherwise.
    /// Refuse a name that something in the directory already answers to.
    fn check_name_is_free(
        &mut self,
        volume_idx: usize,
        directory_idx: usize,
        name: &str,
    ) -> Result<(), Error<D::Error>> {
        match &self.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => {
                if fat.name_is_taken(&mut self.block_cache, &self.open_dirs[directory_idx], name)? {
                    return Err(Error::FileAlreadyExists);
                }
            }
        }
        Ok(())
    }

    /// Is this entry, or the file behind it, already open?
    ///
    /// Two things count. The obvious one is the same directory entry. The
    /// other is a different entry naming the same cluster chain, which
    /// `link_file_in_dir_lfn` deliberately creates: the two entries are
    /// different names for one file, and the open-file rules exist to protect
    /// the file, not the name. Letting both be open at once would allow one
    /// handle to truncate the chain -- freeing its clusters and recording the
    /// new length against its own entry only -- while the other went on
    /// writing to clusters that had been handed back to the volume.
    ///
    /// A chain of `EMPTY` is not a chain: every zero-length file has one, and
    /// they are genuinely unrelated.
    fn file_is_open(&self, raw_volume: RawVolume, dir_entry: &DirEntry) -> bool {
        for f in self.open_files.iter() {
            if f.raw_volume != raw_volume {
                continue;
            }
            let same_entry = f.entry.entry_block == dir_entry.entry_block
                && f.entry.entry_offset == dir_entry.entry_offset;
            let same_chain =
                dir_entry.cluster != ClusterId::EMPTY && f.entry.cluster == dir_entry.cluster;
            if same_entry || same_chain {
                return true;
            }
        }
        false
    }

    fn get_volume_by_id<E: core::error::Error>(
        &self,
        raw_volume: RawVolume,
    ) -> Result<usize, Error<E>> {
        for (idx, v) in self.open_volumes.iter().enumerate() {
            if v.raw_volume == raw_volume {
                return Ok(idx);
            }
        }
        Err(Error::BadHandle)
    }

    fn get_dir_by_id<E: core::error::Error>(
        &self,
        raw_directory: RawDirectory,
    ) -> Result<usize, Error<E>> {
        for (idx, d) in self.open_dirs.iter().enumerate() {
            if d.raw_directory == raw_directory {
                return Ok(idx);
            }
        }
        Err(Error::BadHandle)
    }

    fn get_file_by_id<E: core::error::Error>(&self, raw_file: RawFile) -> Result<usize, Error<E>> {
        for (idx, f) in self.open_files.iter().enumerate() {
            if f.raw_file == raw_file {
                return Ok(idx);
            }
        }
        Err(Error::BadHandle)
    }

    /// This function turns `desired_offset` into an appropriate block to be
    /// read. It either calculates this based on the start of the file, or
    /// from the given start point - whichever is better.
    ///
    /// Returns:
    ///
    /// * the index for the block on the disk that contains the data we want,
    /// * the byte offset into that block for the data we want, and
    /// * how many bytes remain in that block.
    fn find_data_on_disk(
        &mut self,
        volume_idx: usize,
        file_idx: usize,
        start: &mut (u32, ClusterId),
        desired_offset: u32,
    ) -> Result<(BlockIdx, usize, usize), Error<D::Error>>
    where
        D: BlockDevice,
    {
        let bytes_per_cluster = match &self.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.bytes_per_cluster(),
        };
        let file = self.open_files[file_idx].raw_file;
        // do we need to be before our start point?
        if desired_offset < start.0 {
            // user wants to go backwards - start from the beginning of the file
            // because the FAT is only a singly-linked list.
            *start = (0, self.open_files[file_idx].entry.cluster);
        }
        // A checkpoint may lie between there and where we are going.
        if let Some((index, cluster)) = self
            .checkpoints
            .at_or_before(file, desired_offset / bytes_per_cluster)
        {
            if index * bytes_per_cluster > start.0 {
                *start = (index * bytes_per_cluster, cluster);
            }
        }
        // How many clusters forward do we need to go?
        let offset_from_cluster = desired_offset - start.0;
        // walk through the FAT chain
        let num_clusters = offset_from_cluster / bytes_per_cluster;
        for _ in 0..num_clusters {
            start.1 = match &self.open_volumes[volume_idx].volume_type {
                VolumeType::Fat(fat) => fat.next_cluster(&mut self.block_cache, start.1)?,
            };
            start.0 += bytes_per_cluster;
            self.checkpoints
                .passed(file, start.0 / bytes_per_cluster, start.1);
        }
        // How many blocks in are we now?
        let offset_from_cluster = desired_offset - start.0;
        assert!(offset_from_cluster < bytes_per_cluster);
        let num_blocks = BlockCount(offset_from_cluster / Block::LEN_U32);
        let block_idx = match &self.open_volumes[volume_idx].volume_type {
            VolumeType::Fat(fat) => fat.cluster_to_block(start.1),
        } + num_blocks;
        let block_offset = (desired_offset % Block::LEN_U32) as usize;
        let available = Block::LEN - block_offset;
        Ok((block_idx, block_offset, available))
    }
}

/// Transform mode variants (ReadWriteCreate_Or_Append) to simple modes ReadWriteAppend or
/// ReadWriteCreate
fn solve_mode_variant(mode: Mode, dir_entry_is_some: bool) -> Mode {
    let mut mode = mode;
    if mode == Mode::ReadWriteCreateOrAppend {
        if dir_entry_is_some {
            mode = Mode::ReadWriteAppend;
        } else {
            mode = Mode::ReadWriteCreate;
        }
    } else if mode == Mode::ReadWriteCreateOrTruncate {
        if dir_entry_is_some {
            mode = Mode::ReadWriteTruncate;
        } else {
            mode = Mode::ReadWriteCreate;
        }
    }
    mode
}

// ****************************************************************************
//
// Unit Tests
//
// ****************************************************************************

#[cfg(test)]
mod tests {
    use hex_literal::hex;

    use super::*;
    use crate::Timestamp;
    use crate::filesystem::Handle;

    struct DummyBlockDevice;

    struct Clock;

    #[derive(Debug, thiserror::Error)]
    enum Error {
        #[error("unknown error")]
        Unknown,
    }

    impl TimeSource for Clock {
        fn get_timestamp(&self) -> Timestamp {
            // TODO: Return actual time
            Timestamp {
                year_since_1970: 0,
                zero_indexed_month: 0,
                zero_indexed_day: 0,
                hours: 0,
                minutes: 0,
                seconds: 0,
            }
        }
    }

    impl BlockDevice for DummyBlockDevice {
        type Error = Error;

        /// Read one or more blocks, starting at the given block index.
        fn read(&self, blocks: &mut [Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
            // Actual blocks taken from an SD card, except I've changed the start and length of partition 0.
            static BLOCKS: [Block; 3] = [
                Block {
                    contents: [
                        0xfa, 0xb8, 0x00, 0x10, 0x8e, 0xd0, 0xbc, 0x00, 0xb0, 0xb8, 0x00, 0x00,
                        0x8e, 0xd8, 0x8e, 0xc0, // 0x000
                        0xfb, 0xbe, 0x00, 0x7c, 0xbf, 0x00, 0x06, 0xb9, 0x00, 0x02, 0xf3, 0xa4,
                        0xea, 0x21, 0x06, 0x00, // 0x010
                        0x00, 0xbe, 0xbe, 0x07, 0x38, 0x04, 0x75, 0x0b, 0x83, 0xc6, 0x10, 0x81,
                        0xfe, 0xfe, 0x07, 0x75, // 0x020
                        0xf3, 0xeb, 0x16, 0xb4, 0x02, 0xb0, 0x01, 0xbb, 0x00, 0x7c, 0xb2, 0x80,
                        0x8a, 0x74, 0x01, 0x8b, // 0x030
                        0x4c, 0x02, 0xcd, 0x13, 0xea, 0x00, 0x7c, 0x00, 0x00, 0xeb, 0xfe, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x040
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x050
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x060
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x070
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x080
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x090
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x0A0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x0B0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x0C0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x0D0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x0E0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x0F0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x100
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x110
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x120
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x130
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x140
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x150
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x160
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x170
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x180
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x190
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x1A0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x4c, 0xca, 0xde, 0x06,
                        0x00, 0x00, 0x00, 0x04, // 0x1B0
                        0x01, 0x04, 0x0c, 0xfe, 0xc2, 0xff, 0x01, 0x00, 0x00, 0x00, 0x33, 0x22,
                        0x11, 0x00, 0x00, 0x00, // 0x1C0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x1D0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x1E0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x55, 0xaa, // 0x1F0
                    ],
                },
                Block {
                    contents: [
                        0xeb, 0x58, 0x90, 0x6d, 0x6b, 0x66, 0x73, 0x2e, 0x66, 0x61, 0x74, 0x00,
                        0x02, 0x08, 0x20, 0x00, // 0x000
                        0x02, 0x00, 0x00, 0x00, 0x00, 0xf8, 0x00, 0x00, 0x10, 0x00, 0x04, 0x00,
                        0x00, 0x08, 0x00, 0x00, // 0x010
                        0x00, 0x20, 0x76, 0x00, 0x80, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x02, 0x00, 0x00, 0x00, // 0x020
                        0x01, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x030
                        0x80, 0x01, 0x29, 0x0b, 0xa8, 0x89, 0x27, 0x50, 0x69, 0x63, 0x74, 0x75,
                        0x72, 0x65, 0x73, 0x20, // 0x040
                        0x20, 0x20, 0x46, 0x41, 0x54, 0x33, 0x32, 0x20, 0x20, 0x20, 0x0e, 0x1f,
                        0xbe, 0x77, 0x7c, 0xac, // 0x050
                        0x22, 0xc0, 0x74, 0x0b, 0x56, 0xb4, 0x0e, 0xbb, 0x07, 0x00, 0xcd, 0x10,
                        0x5e, 0xeb, 0xf0, 0x32, // 0x060
                        0xe4, 0xcd, 0x16, 0xcd, 0x19, 0xeb, 0xfe, 0x54, 0x68, 0x69, 0x73, 0x20,
                        0x69, 0x73, 0x20, 0x6e, // 0x070
                        0x6f, 0x74, 0x20, 0x61, 0x20, 0x62, 0x6f, 0x6f, 0x74, 0x61, 0x62, 0x6c,
                        0x65, 0x20, 0x64, 0x69, // 0x080
                        0x73, 0x6b, 0x2e, 0x20, 0x20, 0x50, 0x6c, 0x65, 0x61, 0x73, 0x65, 0x20,
                        0x69, 0x6e, 0x73, 0x65, // 0x090
                        0x72, 0x74, 0x20, 0x61, 0x20, 0x62, 0x6f, 0x6f, 0x74, 0x61, 0x62, 0x6c,
                        0x65, 0x20, 0x66, 0x6c, // 0x0A0
                        0x6f, 0x70, 0x70, 0x79, 0x20, 0x61, 0x6e, 0x64, 0x0d, 0x0a, 0x70, 0x72,
                        0x65, 0x73, 0x73, 0x20, // 0x0B0
                        0x61, 0x6e, 0x79, 0x20, 0x6b, 0x65, 0x79, 0x20, 0x74, 0x6f, 0x20, 0x74,
                        0x72, 0x79, 0x20, 0x61, // 0x0C0
                        0x67, 0x61, 0x69, 0x6e, 0x20, 0x2e, 0x2e, 0x2e, 0x20, 0x0d, 0x0a, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x0D0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x0E0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x0F0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x100
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x110
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x120
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x130
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x140
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x150
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x160
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x170
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x180
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x190
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x1A0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x1B0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x1C0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x1D0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x00, 0x00, // 0x1E0
                        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                        0x00, 0x00, 0x55, 0xaa, // 0x1F0
                    ],
                },
                Block {
                    contents: hex!(
                        "52 52 61 41 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00
                         00 00 00 00 72 72 41 61 FF FF FF FF FF FF FF FF
                         00 00 00 00 00 00 00 00 00 00 00 00 00 00 55 AA"
                    ),
                },
            ];
            println!(
                "Reading block {} to {}",
                start_block_idx.0,
                start_block_idx.0 as usize + blocks.len()
            );
            for (idx, block) in blocks.iter_mut().enumerate() {
                let block_idx = start_block_idx.0 as usize + idx;
                if block_idx < BLOCKS.len() {
                    *block = BLOCKS[block_idx].clone();
                } else {
                    return Err(Error::Unknown);
                }
            }
            Ok(())
        }

        /// Write one or more blocks, starting at the given block index.
        fn write(&self, _blocks: &[Block], _start_block_idx: BlockIdx) -> Result<(), Self::Error> {
            unimplemented!();
        }

        /// Determine how many blocks this device can hold.
        fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
            Ok(BlockCount(2))
        }
    }

    #[test]
    fn partition0() {
        let c: VolumeManager<DummyBlockDevice, Clock, 2, 2> =
            VolumeManager::new_with_limits(DummyBlockDevice, Clock, 0xAA00_0000);

        let v = c.open_raw_volume(VolumeIdx(0)).unwrap();
        let expected_id = RawVolume(Handle(0xAA00_0000));
        assert_eq!(v, expected_id);
        assert_eq!(
            &c.data.borrow().open_volumes[0],
            &VolumeInfo {
                raw_volume: expected_id,
                idx: VolumeIdx(0),
                volume_type: VolumeType::Fat(crate::FatVolume {
                    lba_start: BlockIdx(1),
                    num_blocks: BlockCount(0x0011_2233),
                    blocks_per_cluster: 8,
                    first_data_block: BlockCount(15136),
                    fat_start: BlockCount(32),
                    second_fat_start: Some(BlockCount(32 + 0x0000_1D80)),
                    name: fat::VolumeName::create_from_str("Pictures").unwrap(),
                    free_clusters_count: None,
                    fsinfo_dirty: false,
                    next_free_cluster: None,
                    known_full: [0..0, 0..0],
                    cluster_count: 965_788,
                    fat_specific_info: fat::FatSpecificInfo::Fat32(fat::Fat32Info {
                        first_root_dir_cluster: ClusterId(2),
                        info_location: BlockIdx(1) + BlockCount(1),
                    })
                })
            }
        );
    }
}

// ****************************************************************************
//
// End Of File
//
// ****************************************************************************
