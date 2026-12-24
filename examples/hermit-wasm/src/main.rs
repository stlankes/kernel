use std::ffi::OsString;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Instant;

use chrono::Local;
use clap::{Parser, ValueEnum};
use env_logger::{Builder, Target};
#[cfg(target_os = "hermit")]
use hermit as _;
use hermit_wasm::{PREOPENS, is_component, preview1, preview2};
use log::{LevelFilter, debug, info};
use wasmtime::component::Component;
use wasmtime::error::Context;
use wasmtime::{Engine, Module, Precompiled, Result, bail};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
#[command(name = "hermit-wasm")]
#[command(next_line_help = true)]
pub struct Config {
	/// Compiles the WebAssembly module ahead of time, writes the result to
	/// OUTPUT and exits.
	#[arg(long, value_name = "OUTPUT")]
	pub compile: Option<PathBuf>,

	/// Garbage collector for objects of the Wasm GC proposal. Precompiled
	/// files have to be compiled for the same collector.
	#[arg(long, value_enum, default_value_t = Collector::Copying)]
	pub collector: Collector,

	/// Makes the directory HOST available as GUEST (default `.`) instead of the
	/// default directories.
	#[arg(long = "dir", value_name = "HOST[::GUEST]")]
	pub dirs: Vec<String>,

	/// Sets an environment variable for the WebAssembly code.
	#[arg(long = "env", value_name = "KEY=VALUE")]
	pub env: Vec<String>,

	/// Sets the environment variables, which are stored in PATH as
	/// `KEY=VALUE` entries, each terminated by a NUL byte.
	#[arg(long, value_name = "PATH")]
	pub env_file: Option<PathBuf>,

	/// Appends the arguments, which are stored in PATH, each terminated by a
	/// NUL byte, to the arguments of the WebAssembly code.
	#[arg(long, value_name = "PATH")]
	pub args_file: Option<PathBuf>,

	/// Writes the standard output of the WebAssembly code to PATH.
	#[arg(long, value_name = "PATH")]
	pub stdout: Option<PathBuf>,

	/// Writes the standard error of the WebAssembly code to PATH. Log messages
	/// of Hermit-WASM are still written to the original standard error.
	#[arg(long, value_name = "PATH")]
	pub stderr: Option<PathBuf>,

	/// The WebAssembly module to run and arguments to pass to it.
	#[arg(
		value_name = "WASM",
		trailing_var_arg = true,
		allow_hyphen_values = true
	)]
	pub module_and_args: Vec<OsString>,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum Collector {
	/// Copying collector, which also collects cycles
	Copying,
	/// Deferred reference counting, which does not collect cycles
	Drc,
	/// Collector, which never collects garbage
	Null,
}

impl From<Collector> for wasmtime::Collector {
	fn from(collector: Collector) -> Self {
		match collector {
			Collector::Copying => Self::Copying,
			Collector::Drc => Self::DeferredReferenceCounting,
			Collector::Null => Self::Null,
		}
	}
}

static CONFIG: LazyLock<Config> = LazyLock::new(|| {
	let mut config = Config::parse();
	if let Some(path) = &config.args_file {
		let args = read_nul_separated(path).unwrap_or_else(|e| {
			eprintln!("unable to read arguments from {path:?}: {e}");
			std::process::exit(1);
		});
		config
			.module_and_args
			.extend(args.into_iter().map(OsString::from));
	}
	config
});

/// Converts a Preview 1 module into a component with the official adapter.
///
/// Returns `None` if the module cannot be adapted, e.g. because of imports
/// which are not part of WASI.
#[cfg(feature = "preview1-adapter")]
fn adapt_module(module: &[u8]) -> Option<Vec<u8>> {
	use wasi_preview1_component_adapter_provider::{
		WASI_SNAPSHOT_PREVIEW1_ADAPTER_NAME, WASI_SNAPSHOT_PREVIEW1_COMMAND_ADAPTER,
	};

	let now = Instant::now();
	let result = wit_component::ComponentEncoder::default()
		.module(module)
		.and_then(|encoder| {
			encoder.adapter(
				WASI_SNAPSHOT_PREVIEW1_ADAPTER_NAME,
				WASI_SNAPSHOT_PREVIEW1_COMMAND_ADAPTER,
			)
		})
		.and_then(|encoder| encoder.encode());
	match result {
		Ok(component) => {
			debug!("Time to adapt module: {} msec", now.elapsed().as_millis());
			Some(component)
		}
		Err(err) => {
			info!("Unable to adapt module, use built-in Preview 1: {err:#}");
			None
		}
	}
}

/// Reads entries, each terminated by a NUL byte.
fn read_nul_separated(path: &Path) -> Result<Vec<String>> {
	let data = std::fs::read(path)?;
	let data = data.strip_suffix(b"\0").unwrap_or(&data);
	if data.is_empty() {
		return Ok(Vec::new());
	}
	data.split(|byte| *byte == 0)
		.map(|entry| Ok(String::from_utf8(entry.to_vec())?))
		.collect()
}

fn set_env(entry: &str) -> Result<()> {
	let Some((key, value)) = entry.split_once('=') else {
		bail!("environment variable {entry:?} lacks `=`");
	};
	// SAFETY: no other threads exist yet.
	unsafe { std::env::set_var(key, value) };
	Ok(())
}

#[cfg(target_os = "hermit")]
unsafe extern "C" {
	fn sys_dup2(fd1: i32, fd2: i32) -> i32;
}

#[cfg(not(target_os = "hermit"))]
use libc::{dup, dup2};
#[cfg(target_os = "hermit")]
use {hermit_abi::dup, sys_dup2 as dup2};

/// Redirects the file descriptor `fd` to the file at `path`.
fn redirect(fd: i32, path: &Path) -> Result<()> {
	let file = std::fs::File::create(path).with_context(|| format!("unable to create {path:?}"))?;
	if unsafe { dup2(file.as_raw_fd(), fd) } < 0 {
		bail!("unable to redirect file descriptor {fd} to {path:?}");
	}
	Ok(())
}

pub fn main() -> Result<()> {
	if let Some(path) = &CONFIG.env_file {
		for entry in read_nul_separated(path)? {
			set_env(&entry)?;
		}
	}
	for entry in &CONFIG.env {
		set_env(entry)?;
	}

	let preopens = CONFIG
		.dirs
		.iter()
		.map(|dir| match dir.split_once("::") {
			Some((host, guest)) => (PathBuf::from(host), guest.to_string()),
			None => (PathBuf::from(dir), String::from(".")),
		})
		.collect::<Vec<_>>();
	if !preopens.is_empty() {
		PREOPENS.set(preopens).unwrap();
	}

	// Log messages keep using the original standard error.
	let log_target = if CONFIG.stderr.is_some() {
		let fd = unsafe { dup(2) };
		if fd < 0 {
			bail!("unable to duplicate standard error");
		}
		Target::Pipe(Box::new(unsafe { std::fs::File::from_raw_fd(fd) }))
	} else {
		Target::Stderr
	};
	if let Some(path) = &CONFIG.stdout {
		redirect(1, path)?;
	}
	if let Some(path) = &CONFIG.stderr {
		redirect(2, path)?;
	}

	Builder::new()
		.target(log_target)
		.filter_level(LevelFilter::Info)
		.parse_env("RUST_LOG")
		.format(|buf, record| {
			writeln!(
				buf,
				"[{} {}] {}",
				record.level(),
				//Format like you want to: <-----------------
				Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
				record.args()
			)
		})
		.init();

	let mut config = wasmtime::Config::new();
	config.collector(CONFIG.collector.into());
	// Hermit provides a stack of 512 KiB, which is also used by the host functions.
	#[cfg(target_os = "hermit")]
	config.max_wasm_stack(256 << 10);
	// Handle traps with Unix signals on macOS as on Linux instead of Mach ports.
	// On other systems, the option has no effect.
	config.macos_use_mach_ports(false);
	debug!("Configuration of Wasmtime: {config:?}");
	let engine = Engine::new(&config)?;

	if CONFIG.module_and_args.is_empty() {
		eprintln!("No WebAssembly module specified. Please provide a .wasm file to run.");
		std::process::exit(1);
	}
	let fname = &CONFIG.module_and_args[0];
	let buffer = std::fs::read(fname).with_context(|| format!("unable to read {fname:?}"))?;
	#[cfg(feature = "preview1-adapter")]
	let buffer = if Engine::detect_precompiled(&buffer).is_none() && !is_component(&buffer) {
		adapt_module(&buffer).unwrap_or(buffer)
	} else {
		buffer
	};

	if let Some(output) = &CONFIG.compile {
		info!("Compile {fname:?} to {output:?}");
		let compiled = if is_component(&buffer) {
			engine.precompile_component(&buffer)?
		} else {
			engine.precompile_module(&buffer)?
		};
		std::fs::write(output, compiled).with_context(|| format!("unable to write {output:?}"))?;
		std::process::exit(0);
	}

	info!("Start Hermit-WASM: {fname:?}");
	let now = Instant::now();
	let precompiled = Engine::detect_precompiled(&buffer);
	let code = match precompiled {
		// SAFETY: precompiled files contain native code, which is executed
		// without validation, so only files from trusted sources may be loaded.
		Some(Precompiled::Component) => {
			let component = unsafe { Component::deserialize(&engine, &buffer)? };
			debug!("Time to load component: {} msec", now.elapsed().as_millis());
			preview2::run(&engine, &component, &CONFIG.module_and_args)?
		}
		Some(Precompiled::Module) => {
			let module = unsafe { Module::deserialize(&engine, &buffer)? };
			debug!("Time to load module: {} msec", now.elapsed().as_millis());
			preview1::run(&engine, &module, &CONFIG.module_and_args)?
		}
		None if is_component(&buffer) => {
			let component = Component::new(&engine, &buffer)?;
			debug!(
				"Time to create component: {} msec",
				now.elapsed().as_millis()
			);
			preview2::run(&engine, &component, &CONFIG.module_and_args)?
		}
		None => {
			let module = Module::new(&engine, &buffer)?;
			debug!("Time to create module: {} msec", now.elapsed().as_millis());
			preview1::run(&engine, &module, &CONFIG.module_and_args)?
		}
	};

	std::process::exit(code);
}
