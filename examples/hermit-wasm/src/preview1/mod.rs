use std::ffi::OsString;

use log::debug;
use wasmtime::error::Context;
use wasmtime::*;

mod bindings;

fn add_bench_to_linker<T: 'static>(linker: &mut Linker<T>) -> Result<()> {
	linker.func_wrap("bench", "start", crate::bench::start)?;
	linker.func_wrap("bench", "end", crate::bench::end)?;

	Ok(())
}

pub fn run(
	engine: &Engine,
	module: &Module,
	#[allow(unused_variables)] module_and_args: &'static [OsString],
) -> Result<i32> {
	debug!("Create Linker");
	#[allow(unused_mut)]
	let mut linker = Linker::new(engine);

	if module
		.imports()
		.any(|i| i.module() == "wasi_snapshot_preview1")
	{
		bindings::init(&mut linker, module_and_args)?;
	}
	if module.imports().any(|i| i.module() == "bench") {
		add_bench_to_linker(&mut linker)?;
	}

	// All wasm objects operate within the context of a "store". Each
	// `Store` has a type parameter to store host-specific data, which in
	// this case we're using `4` for.
	let mut store = Store::new(engine, 4);
	let instance = linker.instantiate(&mut store, module)?;

	debug!("Try to find symbol _start");
	let func = instance.get_func(&mut store, "_start").unwrap();

	let ty = func.ty(&store);
	if ty.params().len() > 0 {
		panic!("Currently, _start should not receive arguments");
	}

	// Invoke the function and then afterwards print all the results that came
	// out, if there are any.
	let mut results = vec![Val::null_func_ref(); ty.results().len()];
	let values = Vec::new();
	func.call(&mut store, &values, &mut results)
		.context("failed to invoke _start")?;

	Ok(0)
}
