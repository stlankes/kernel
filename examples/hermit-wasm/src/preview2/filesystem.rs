use std::fmt;
use std::fs::{self, File, FileType, Metadata, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use wasmtime::component::{Resource, ResourceTableError};
use wasmtime_wasi_io::bytes::Bytes;
use wasmtime_wasi_io::poll::Pollable;
use wasmtime_wasi_io::streams::{
	DynInputStream, DynOutputStream, InputStream, OutputStream, StreamError, StreamResult,
};

use crate::preview2::WasiCtx;
use crate::preview2::bindings::clocks::wall_clock::Datetime;
use crate::preview2::bindings::filesystem::preopens;
use crate::preview2::bindings::filesystem::types::{
	self, Advice, DescriptorFlags, DescriptorStat, DescriptorType, DirectoryEntry, ErrorCode,
	Filesize, MetadataHashValue, NewTimestamp, OpenFlags, PathFlags,
};

/// Directories which are made available to the component, if they exist.
const PREOPENS: &[&str] = &["/tmp", "/root"];

pub enum Descriptor {
	File {
		file: Arc<Mutex<File>>,
		flags: DescriptorFlags,
		path: PathBuf,
	},
	Dir {
		path: PathBuf,
		flags: DescriptorFlags,
	},
}

pub struct DirectoryEntryStream(std::vec::IntoIter<DirectoryEntry>);

/// Error of a `wasi:filesystem` operation, either reported to the guest
/// as `error-code` or turned into a trap.
#[derive(Debug)]
pub enum FsError {
	Code(ErrorCode),
	Trap(wasmtime::Error),
}

pub type FsResult<T> = Result<T, FsError>;

impl fmt::Display for FsError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			FsError::Code(code) => write!(f, "{code:?}"),
			FsError::Trap(e) => write!(f, "{e}"),
		}
	}
}

impl std::error::Error for FsError {}

impl From<ErrorCode> for FsError {
	fn from(code: ErrorCode) -> Self {
		FsError::Code(code)
	}
}

impl From<ResourceTableError> for FsError {
	fn from(e: ResourceTableError) -> Self {
		FsError::Trap(e.into())
	}
}

impl From<io::Error> for FsError {
	fn from(e: io::Error) -> Self {
		use io::ErrorKind::*;

		#[cfg(target_os = "hermit")]
		const ELOOP: i32 = hermit_abi::errno::ELOOP;
		#[cfg(not(target_os = "hermit"))]
		const ELOOP: i32 = libc::ELOOP;

		if e.raw_os_error() == Some(ELOOP) {
			return FsError::Code(ErrorCode::Loop);
		}

		FsError::Code(match e.kind() {
			NotFound => ErrorCode::NoEntry,
			PermissionDenied => ErrorCode::Access,
			AlreadyExists => ErrorCode::Exist,
			InvalidInput | InvalidData => ErrorCode::Invalid,
			Unsupported => ErrorCode::Unsupported,
			IsADirectory => ErrorCode::IsDirectory,
			NotADirectory => ErrorCode::NotDirectory,
			DirectoryNotEmpty => ErrorCode::NotEmpty,
			ReadOnlyFilesystem => ErrorCode::ReadOnly,
			StorageFull => ErrorCode::InsufficientSpace,
			FileTooLarge => ErrorCode::FileTooLarge,
			Interrupted => ErrorCode::Interrupted,
			WouldBlock => ErrorCode::WouldBlock,
			OutOfMemory => ErrorCode::InsufficientMemory,
			CrossesDevices => ErrorCode::CrossDevice,
			ResourceBusy => ErrorCode::Busy,
			_ => ErrorCode::Io,
		})
	}
}

fn unsupported<T>() -> FsResult<T> {
	Err(ErrorCode::Unsupported.into())
}

/// Joins `path` to `base` without leaving `base`.
fn resolve(base: &Path, path: &str) -> FsResult<PathBuf> {
	if path.starts_with('/') {
		return Err(ErrorCode::NotPermitted.into());
	}

	let mut resolved = base.to_path_buf();
	let mut depth = 0usize;
	for component in path.split('/') {
		match component {
			"" | "." => {}
			".." if depth > 0 => {
				resolved.pop();
				depth -= 1;
			}
			".." => return Err(ErrorCode::NotPermitted.into()),
			name => {
				resolved.push(name);
				depth += 1;
			}
		}
	}

	Ok(resolved)
}

fn descriptor_type(metadata: &Metadata) -> DescriptorType {
	file_descriptor_type(metadata.file_type())
}

fn file_descriptor_type(file_type: FileType) -> DescriptorType {
	if file_type.is_dir() {
		DescriptorType::Directory
	} else if file_type.is_file() {
		DescriptorType::RegularFile
	} else if file_type.is_symlink() {
		DescriptorType::SymbolicLink
	} else {
		DescriptorType::Unknown
	}
}

fn datetime(time: io::Result<SystemTime>) -> Option<Datetime> {
	let duration = time.ok()?.duration_since(UNIX_EPOCH).ok()?;
	Some(Datetime {
		seconds: duration.as_secs(),
		nanoseconds: duration.subsec_nanos(),
	})
}

fn descriptor_stat(metadata: &Metadata) -> DescriptorStat {
	DescriptorStat {
		type_: descriptor_type(metadata),
		link_count: 1,
		size: metadata.len(),
		data_access_timestamp: datetime(metadata.accessed()),
		data_modification_timestamp: datetime(metadata.modified()),
		status_change_timestamp: None,
	}
}

struct FileInputStream {
	file: Arc<Mutex<File>>,
	position: u64,
}

#[wasmtime_wasi_io::async_trait]
impl Pollable for FileInputStream {
	async fn ready(&mut self) {}
}

impl InputStream for FileInputStream {
	fn read(&mut self, size: usize) -> StreamResult<Bytes> {
		let mut file = self.file.lock().unwrap();
		let mut buf = vec![0; size];
		let n = file
			.seek(SeekFrom::Start(self.position))
			.and_then(|_| file.read(&mut buf))
			.map_err(|e| StreamError::LastOperationFailed(e.into()))?;
		if n == 0 && size > 0 {
			return Err(StreamError::Closed);
		}
		buf.truncate(n);
		self.position += n as u64;
		Ok(buf.into())
	}
}

struct FileOutputStream {
	file: Arc<Mutex<File>>,
	/// Write position, `None` appends to the end of the file
	position: Option<u64>,
}

#[wasmtime_wasi_io::async_trait]
impl Pollable for FileOutputStream {
	async fn ready(&mut self) {}
}

impl OutputStream for FileOutputStream {
	fn write(&mut self, bytes: Bytes) -> StreamResult<()> {
		let mut file = self.file.lock().unwrap();
		let pos = match self.position {
			Some(position) => SeekFrom::Start(position),
			None => SeekFrom::End(0),
		};
		file.seek(pos)
			.and_then(|_| file.write_all(&bytes))
			.map_err(|e| StreamError::LastOperationFailed(e.into()))?;
		if let Some(position) = &mut self.position {
			*position += bytes.len() as u64;
		}
		Ok(())
	}

	fn flush(&mut self) -> StreamResult<()> {
		self.file
			.lock()
			.unwrap()
			.flush()
			.map_err(|e| StreamError::LastOperationFailed(e.into()))
	}

	fn check_write(&mut self) -> StreamResult<usize> {
		Ok(1024 * 1024)
	}
}

impl WasiCtx {
	fn dir_path(&self, fd: &Resource<Descriptor>) -> FsResult<PathBuf> {
		match self.table.get(fd)? {
			Descriptor::Dir { path, .. } => Ok(path.clone()),
			Descriptor::File { .. } => Err(ErrorCode::NotDirectory.into()),
		}
	}

	fn file(
		&self,
		fd: &Resource<Descriptor>,
		required: DescriptorFlags,
	) -> FsResult<Arc<Mutex<File>>> {
		match self.table.get(fd)? {
			Descriptor::File { file, flags, .. } if flags.contains(required) => Ok(file.clone()),
			Descriptor::File { .. } => Err(ErrorCode::BadDescriptor.into()),
			Descriptor::Dir { .. } => Err(ErrorCode::IsDirectory.into()),
		}
	}
}

impl WasiCtx {
	/// Hash, which identifies the object behind `fd` within this instance.
	fn descriptor_hash(&self, fd: &Resource<Descriptor>) -> FsResult<MetadataHashValue> {
		match self.table.get(fd)? {
			Descriptor::File { path, .. } | Descriptor::Dir { path, .. } => object_hash(path),
		}
	}
}

/// Identifies a file system object by its device and inode number if the file
/// system provides them, otherwise by its path.
fn object_hash(path: &Path) -> FsResult<MetadataHashValue> {
	let mut hasher = DefaultHasher::new();
	match inode(path)? {
		Some((dev, ino)) => (0u8, dev, ino).hash(&mut hasher),
		None => (1u8, path).hash(&mut hasher),
	}
	let lower = hasher.finish();
	lower.hash(&mut hasher);
	Ok(MetadataHashValue {
		lower,
		upper: hasher.finish(),
	})
}

#[cfg(target_os = "hermit")]
fn inode(path: &Path) -> FsResult<Option<(u64, u64)>> {
	let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
		.map_err(|_| ErrorCode::Invalid)?;
	let mut stat = std::mem::MaybeUninit::<hermit_abi::stat>::zeroed();
	if unsafe { hermit_abi::stat(path.as_ptr(), stat.as_mut_ptr()) } < 0 {
		return Err(io::Error::last_os_error().into());
	}
	let stat = unsafe { stat.assume_init() };
	Ok((stat.st_ino != 0).then_some((stat.st_dev, stat.st_ino)))
}

#[cfg(not(target_os = "hermit"))]
fn inode(path: &Path) -> FsResult<Option<(u64, u64)>> {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt;

		let metadata = fs::metadata(path)?;
		Ok(Some((metadata.dev(), metadata.ino())))
	}
	#[cfg(not(unix))]
	{
		fs::metadata(path)?;
		Ok(None)
	}
}

#[cfg(target_os = "hermit")]
fn timespec(time: NewTimestamp) -> FsResult<hermit_abi::timespec> {
	Ok(match time {
		NewTimestamp::NoChange => hermit_abi::timespec {
			tv_sec: 0,
			tv_nsec: hermit_abi::UTIME_OMIT,
		},
		NewTimestamp::Now => hermit_abi::timespec {
			tv_sec: 0,
			tv_nsec: hermit_abi::UTIME_NOW,
		},
		NewTimestamp::Timestamp(time) => hermit_abi::timespec {
			tv_sec: time.seconds.try_into().map_err(|_| ErrorCode::Overflow)?,
			tv_nsec: time
				.nanoseconds
				.try_into()
				.map_err(|_| ErrorCode::Invalid)?,
		},
	})
}

#[cfg(target_os = "hermit")]
fn set_file_times(file: &File, atim: NewTimestamp, mtim: NewTimestamp) -> FsResult<()> {
	use std::os::fd::AsRawFd;

	let times = [timespec(atim)?, timespec(mtim)?];
	if unsafe { hermit_abi::futimens(file.as_raw_fd(), times.as_ptr()) } < 0 {
		return Err(io::Error::last_os_error().into());
	}
	Ok(())
}

#[cfg(not(target_os = "hermit"))]
fn set_file_times(file: &File, atim: NewTimestamp, mtim: NewTimestamp) -> FsResult<()> {
	let system_time = |time: NewTimestamp| match time {
		NewTimestamp::NoChange => None,
		NewTimestamp::Now => Some(SystemTime::now()),
		NewTimestamp::Timestamp(time) => {
			Some(UNIX_EPOCH + std::time::Duration::new(time.seconds, time.nanoseconds))
		}
	};
	let mut times = fs::FileTimes::new();
	if let Some(atime) = system_time(atim) {
		times = times.set_accessed(atime);
	}
	if let Some(mtime) = system_time(mtim) {
		times = times.set_modified(mtime);
	}
	Ok(file.set_times(times)?)
}

#[cfg(target_os = "hermit")]
fn set_len(file: &File, size: Filesize) -> FsResult<()> {
	use std::os::fd::AsRawFd;

	let size = usize::try_from(size).map_err(|_| ErrorCode::FileTooLarge)?;
	if unsafe { hermit_abi::ftruncate(file.as_raw_fd(), size) } < 0 {
		return Err(io::Error::last_os_error().into());
	}
	Ok(())
}

#[cfg(not(target_os = "hermit"))]
fn set_len(file: &File, size: Filesize) -> FsResult<()> {
	Ok(file.set_len(size)?)
}

impl types::Host for WasiCtx {
	fn convert_error_code(&mut self, err: FsError) -> wasmtime::Result<ErrorCode> {
		match err {
			FsError::Code(code) => Ok(code),
			FsError::Trap(e) => Err(e),
		}
	}

	fn filesystem_error_code(
		&mut self,
		_err: Resource<wasmtime::Error>,
	) -> wasmtime::Result<Option<ErrorCode>> {
		Ok(None)
	}
}

impl types::HostDescriptor for WasiCtx {
	fn read_via_stream(
		&mut self,
		fd: Resource<Descriptor>,
		offset: Filesize,
	) -> FsResult<Resource<DynInputStream>> {
		let file = self.file(&fd, DescriptorFlags::READ)?;
		let stream: DynInputStream = Box::new(FileInputStream {
			file,
			position: offset,
		});
		Ok(self.table.push(stream)?)
	}

	fn write_via_stream(
		&mut self,
		fd: Resource<Descriptor>,
		offset: Filesize,
	) -> FsResult<Resource<DynOutputStream>> {
		let file = self.file(&fd, DescriptorFlags::WRITE)?;
		let stream: DynOutputStream = Box::new(FileOutputStream {
			file,
			position: Some(offset),
		});
		Ok(self.table.push(stream)?)
	}

	fn append_via_stream(
		&mut self,
		fd: Resource<Descriptor>,
	) -> FsResult<Resource<DynOutputStream>> {
		let file = self.file(&fd, DescriptorFlags::WRITE)?;
		let stream: DynOutputStream = Box::new(FileOutputStream {
			file,
			position: None,
		});
		Ok(self.table.push(stream)?)
	}

	fn advise(
		&mut self,
		fd: Resource<Descriptor>,
		_offset: Filesize,
		_len: Filesize,
		_advice: Advice,
	) -> FsResult<()> {
		// The advice is only a hint, which may be ignored.
		self.file(&fd, DescriptorFlags::empty())?;
		Ok(())
	}

	fn sync_data(&mut self, fd: Resource<Descriptor>) -> FsResult<()> {
		match self.table.get(&fd)? {
			Descriptor::File { file, flags, .. } if flags.contains(DescriptorFlags::WRITE) => {
				Ok(file.lock().unwrap().sync_data()?)
			}
			Descriptor::File { .. } | Descriptor::Dir { .. } => Ok(()),
		}
	}

	fn get_flags(&mut self, fd: Resource<Descriptor>) -> FsResult<DescriptorFlags> {
		match self.table.get(&fd)? {
			Descriptor::File { flags, .. } | Descriptor::Dir { flags, .. } => Ok(*flags),
		}
	}

	fn get_type(&mut self, fd: Resource<Descriptor>) -> FsResult<DescriptorType> {
		match self.table.get(&fd)? {
			Descriptor::File { file, .. } => Ok(descriptor_type(&file.lock().unwrap().metadata()?)),
			Descriptor::Dir { .. } => Ok(DescriptorType::Directory),
		}
	}

	fn set_size(&mut self, fd: Resource<Descriptor>, size: Filesize) -> FsResult<()> {
		let file = self.file(&fd, DescriptorFlags::WRITE)?;
		set_len(&file.lock().unwrap(), size)
	}

	fn set_times(
		&mut self,
		fd: Resource<Descriptor>,
		atim: NewTimestamp,
		mtim: NewTimestamp,
	) -> FsResult<()> {
		match self.table.get(&fd)? {
			Descriptor::File { file, .. } => set_file_times(&file.lock().unwrap(), atim, mtim),
			Descriptor::Dir { path, .. } => set_file_times(&File::open(path)?, atim, mtim),
		}
	}

	fn read(
		&mut self,
		fd: Resource<Descriptor>,
		len: Filesize,
		offset: Filesize,
	) -> FsResult<(Vec<u8>, bool)> {
		let file = self.file(&fd, DescriptorFlags::READ)?;
		let mut file = file.lock().unwrap();
		file.seek(SeekFrom::Start(offset))?;
		let mut data = vec![];
		(&mut *file).take(len).read_to_end(&mut data)?;
		let eof = (data.len() as Filesize) < len;
		Ok((data, eof))
	}

	fn write(
		&mut self,
		fd: Resource<Descriptor>,
		buf: Vec<u8>,
		offset: Filesize,
	) -> FsResult<Filesize> {
		let file = self.file(&fd, DescriptorFlags::WRITE)?;
		let mut file = file.lock().unwrap();
		file.seek(SeekFrom::Start(offset))?;
		file.write_all(&buf)?;
		Ok(buf.len() as Filesize)
	}

	fn read_directory(
		&mut self,
		fd: Resource<Descriptor>,
	) -> FsResult<Resource<DirectoryEntryStream>> {
		let path = self.dir_path(&fd)?;
		let mut entries = Vec::new();
		for entry in fs::read_dir(path)? {
			let entry = entry?;
			// Some file systems do not report the type in the directory entry.
			let mut type_ = entry
				.file_type()
				.map_or(DescriptorType::Unknown, file_descriptor_type);
			if type_ == DescriptorType::Unknown {
				type_ = fs::symlink_metadata(entry.path())
					.as_ref()
					.map_or(DescriptorType::Unknown, descriptor_type);
			}
			entries.push(DirectoryEntry {
				type_,
				name: entry
					.file_name()
					.into_string()
					.map_err(|_| ErrorCode::IllegalByteSequence)?,
			});
		}
		Ok(self.table.push(DirectoryEntryStream(entries.into_iter()))?)
	}

	fn sync(&mut self, fd: Resource<Descriptor>) -> FsResult<()> {
		match self.table.get(&fd)? {
			Descriptor::File { file, flags, .. } if flags.contains(DescriptorFlags::WRITE) => {
				Ok(file.lock().unwrap().sync_all()?)
			}
			Descriptor::File { .. } | Descriptor::Dir { .. } => Ok(()),
		}
	}

	fn create_directory_at(&mut self, fd: Resource<Descriptor>, path: String) -> FsResult<()> {
		let path = resolve(&self.dir_path(&fd)?, &path)?;
		fs::create_dir(path)?;
		Ok(())
	}

	fn stat(&mut self, fd: Resource<Descriptor>) -> FsResult<DescriptorStat> {
		let metadata = match self.table.get(&fd)? {
			Descriptor::File { file, .. } => file.lock().unwrap().metadata()?,
			Descriptor::Dir { path, .. } => fs::metadata(path)?,
		};
		Ok(descriptor_stat(&metadata))
	}

	fn stat_at(
		&mut self,
		fd: Resource<Descriptor>,
		path_flags: PathFlags,
		path: String,
	) -> FsResult<DescriptorStat> {
		let path = resolve(&self.dir_path(&fd)?, &path)?;
		let metadata = if path_flags.contains(PathFlags::SYMLINK_FOLLOW) {
			fs::metadata(path)?
		} else {
			fs::symlink_metadata(path)?
		};
		Ok(descriptor_stat(&metadata))
	}

	fn set_times_at(
		&mut self,
		fd: Resource<Descriptor>,
		_path_flags: PathFlags,
		path: String,
		atim: NewTimestamp,
		mtim: NewTimestamp,
	) -> FsResult<()> {
		let path = resolve(&self.dir_path(&fd)?, &path)?;
		set_file_times(&File::open(path)?, atim, mtim)
	}

	fn link_at(
		&mut self,
		_fd: Resource<Descriptor>,
		_old_path_flags: PathFlags,
		_old_path: String,
		_new_fd: Resource<Descriptor>,
		_new_path: String,
	) -> FsResult<()> {
		unsupported()
	}

	fn open_at(
		&mut self,
		fd: Resource<Descriptor>,
		_path_flags: PathFlags,
		path: String,
		open_flags: OpenFlags,
		flags: DescriptorFlags,
	) -> FsResult<Resource<Descriptor>> {
		let trailing_slash = path.ends_with('/');
		let path = resolve(&self.dir_path(&fd)?, &path)?;
		let metadata = fs::metadata(&path);
		let is_dir = metadata.as_ref().is_ok_and(|metadata| metadata.is_dir());

		let descriptor = if open_flags.contains(OpenFlags::DIRECTORY) || trailing_slash || is_dir {
			if !is_dir {
				return Err(match metadata {
					Ok(_) => ErrorCode::NotDirectory.into(),
					Err(err) => err.into(),
				});
			}
			if flags.contains(DescriptorFlags::WRITE) {
				return Err(ErrorCode::IsDirectory.into());
			}
			Descriptor::Dir { path, flags }
		} else {
			let create = open_flags.contains(OpenFlags::CREATE);
			let truncate = open_flags.contains(OpenFlags::TRUNCATE);
			let write = flags.contains(DescriptorFlags::WRITE);
			// In contrast to POSIX, std requires an access mode and write
			// access for creating or truncating. Access is still checked
			// against `flags`.
			let file = OpenOptions::new()
				.read(flags.contains(DescriptorFlags::READ) || !write)
				.write(write || create || truncate)
				.create(create)
				.create_new(open_flags.contains(OpenFlags::EXCLUSIVE))
				.truncate(truncate)
				.open(&path)?;
			Descriptor::File {
				file: Arc::new(Mutex::new(file)),
				flags,
				path,
			}
		};

		Ok(self.table.push(descriptor)?)
	}

	fn readlink_at(&mut self, _fd: Resource<Descriptor>, _path: String) -> FsResult<String> {
		unsupported()
	}

	fn remove_directory_at(&mut self, fd: Resource<Descriptor>, path: String) -> FsResult<()> {
		let path = resolve(&self.dir_path(&fd)?, &path)?;
		fs::remove_dir(path)?;
		Ok(())
	}

	fn rename_at(
		&mut self,
		_fd: Resource<Descriptor>,
		_old_path: String,
		_new_fd: Resource<Descriptor>,
		_new_path: String,
	) -> FsResult<()> {
		unsupported()
	}

	fn symlink_at(
		&mut self,
		_fd: Resource<Descriptor>,
		_old_path: String,
		_new_path: String,
	) -> FsResult<()> {
		unsupported()
	}

	fn unlink_file_at(&mut self, fd: Resource<Descriptor>, path: String) -> FsResult<()> {
		let trailing_slash = path.ends_with('/');
		let path = resolve(&self.dir_path(&fd)?, &path)?;
		if trailing_slash && fs::metadata(&path).is_ok_and(|metadata| !metadata.is_dir()) {
			return Err(ErrorCode::NotDirectory.into());
		}
		fs::remove_file(path)?;
		Ok(())
	}

	fn is_same_object(
		&mut self,
		fd: Resource<Descriptor>,
		other: Resource<Descriptor>,
	) -> wasmtime::Result<bool> {
		let hash = |ctx: &Self, fd| match ctx.descriptor_hash(fd) {
			Ok(hash) => Ok(Some(hash)),
			Err(FsError::Code(_)) => Ok(None),
			Err(FsError::Trap(e)) => Err(e),
		};
		match (hash(self, &fd)?, hash(self, &other)?) {
			(Some(a), Some(b)) => Ok(a.lower == b.lower && a.upper == b.upper),
			_ => Ok(false),
		}
	}

	fn metadata_hash(&mut self, fd: Resource<Descriptor>) -> FsResult<MetadataHashValue> {
		self.descriptor_hash(&fd)
	}

	fn metadata_hash_at(
		&mut self,
		fd: Resource<Descriptor>,
		_path_flags: PathFlags,
		path: String,
	) -> FsResult<MetadataHashValue> {
		object_hash(&resolve(&self.dir_path(&fd)?, &path)?)
	}

	fn drop(&mut self, fd: Resource<Descriptor>) -> wasmtime::Result<()> {
		self.table.delete(fd)?;
		Ok(())
	}
}

impl types::HostDirectoryEntryStream for WasiCtx {
	fn read_directory_entry(
		&mut self,
		stream: Resource<DirectoryEntryStream>,
	) -> FsResult<Option<DirectoryEntry>> {
		Ok(self.table.get_mut(&stream)?.0.next())
	}

	fn drop(&mut self, stream: Resource<DirectoryEntryStream>) -> wasmtime::Result<()> {
		self.table.delete(stream)?;
		Ok(())
	}
}

impl preopens::Host for WasiCtx {
	fn get_directories(&mut self) -> wasmtime::Result<Vec<(Resource<Descriptor>, String)>> {
		let mut directories = Vec::new();
		if let Some(preopens) = crate::PREOPENS.get() {
			for (path, name) in preopens {
				let descriptor = Descriptor::Dir {
					path: path.clone(),
					flags: DescriptorFlags::READ | DescriptorFlags::MUTATE_DIRECTORY,
				};
				directories.push((self.table.push(descriptor)?, name.clone()));
			}
			return Ok(directories);
		}
		let module_dir = self
			.args
			.first()
			.and_then(|module| Path::new(module).parent())
			.filter(|dir| !dir.as_os_str().is_empty())
			.unwrap_or(Path::new("."));
		let descriptor = Descriptor::Dir {
			path: module_dir.to_path_buf(),
			flags: DescriptorFlags::READ | DescriptorFlags::MUTATE_DIRECTORY,
		};
		directories.push((self.table.push(descriptor)?, String::from(".")));
		for name in PREOPENS.iter().filter(|name| Path::new(name).is_dir()) {
			let descriptor = Descriptor::Dir {
				path: PathBuf::from(name),
				flags: DescriptorFlags::READ | DescriptorFlags::MUTATE_DIRECTORY,
			};
			directories.push((self.table.push(descriptor)?, name.to_string()));
		}
		Ok(directories)
	}
}
