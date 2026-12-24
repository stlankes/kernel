# Hermit-WASM - Running WASM modules inside a lightweight VM

[![Crates.io](https://img.shields.io/crates/v/hermit-wasm.svg)](https://crates.io/crates/hermit-wasm)
[![License](https://img.shields.io/crates/l/hermit-wasm.svg)](https://img.shields.io/crates/l/hermit-wasm.svg)

_Hermit-WASM_ is able to run WASM Modules on top of the Unikernel [Hermit](https://hermit-os.org/) inside a lightweight virtual machine. Its purpose is to enable applications to safely run untrusted or third party WASM code within a VM with very low latency/overhead.

The current version of _Hermit-WASM_ requires the Rust's nightly compiler and is a prototype, which supports the target [wasm32-wasip1](https://doc.rust-lang.org/rustc/platform-support/wasm32-wasip1.html) and [wasm32-wasip2](https://doc.rust-lang.org/rustc/platform-support/wasm32-wasip2.html). In addition, _Hermit-WASM_ realizes only a subset of the required bindings.

## Requirements

* [`rustup`](https://www.rust-lang.org/tools/install)
* Install required toolchains: `rustup target add wasm32-wasip1 wasm32-wasip2`

## Building from source

To build from source, simply checkout the code and use `cargo build` with a hermit target. The following commands build _Hermit-WASM_ for _aarch64_ processors:

```sh
# clone Hermit repository
git clone https://github.com/hermit-os/kernel.git
# switch the directory of the Hermit repository
cd kernel
# build Hermit-WASM
cargo build -Zbuild-std=std,panic_abort -Zbuild-std-features=compiler-builtins-mem --target aarch64-unknown-hermit -p hermit-wasm --release
```

To build _Hermit-WASM_ for other architecture, replace _aarch64-unknown-hermit_ by _x86_64-unknown-hermit_ for the x86 architecture or _riscv64gc-unknown-hermit_ for RISC-V architecture.

The following features are enabled by default and can be disabled with `--no-default-features`:

| Feature | Description |
|---|---|
| `tcp` | TCP sockets (`wasi:sockets/tcp`) |
| `udp` | UDP sockets (`wasi:sockets/udp`) |
| `dns` | Name resolution (`wasi:sockets/ip-name-lookup`) |
| `preview1-adapter` | Runs Preview 1 modules with the official adapter on top of the Preview 2 implementation |

## Usage

This guideline assumes that Linux is used as host operating system on top of aarch64 processor and [virtiofsd](https://virtio-fs.gitlab) is installed. In addition, the host offers KVM to accelerate the virtual machine.

Build demo application _wasm-test_ for the target _wasm32-wasip1_.
```sh
cargo build --target wasm32-wasip1  --release -p wasm-test
```

If Qemu is used as hypervisor, download the loader binary from its [releases page](https://github.com/hermit-os/loader/releases)
and build _Hermit-WASM_ with the virtio-fs driver and support for the loader:
```sh
cargo build -Zbuild-std=std,panic_abort --target aarch64-unknown-hermit --release -p hermit-wasm \
	--features hermit/pci,hermit/virtio-fs,hermit/loader
```

Use _virtiofsd_ to provide the target directory for _Hermit-WASM_.
```sh
virtiofsd --socket-path=./vhostqemu --shared-dir ./target/wasm32-wasip1/release --announce-submounts --sandbox none --seccomp none --inode-file-handles=never
```

Start _Hermit-WASM_ within the hypervisor Qemu as followed:
```sh
qemu-system-aarch64 --enable-kvm -machine virt,gic-version=3 -cpu host \
	-smp 1 -m 1G -display none -serial stdio \
	-kernel hermit-loader-aarch64 \
	-device guest-loader,addr=0x48000000,initrd=target/aarch64-unknown-hermit/release/hermit-wasm \
	-append "-- /root/wasm-test.wasm" \
	-chardev socket,id=char0,path=./vhostqemu \
	-device vhost-user-fs-pci,queue-size=1024,chardev=char0,tag=root \
	-object memory-backend-file,id=mem,size=1G,mem-path=/dev/shm,share=on \
	-numa node,memdev=mem
```

### Options

The kernel parameters before `--` belong to _Hermit_, the options of _Hermit-WASM_ follow after it and precede the name of the module.
Everything after the name of the module is passed to the module.

| Option | Description |
|---|---|
| `--dir HOST[::GUEST]` | Makes the directory `HOST` of _Hermit_ available as `GUEST` (default `.`) |
| `--env KEY=VALUE` | Sets an environment variable |
| `--env-file PATH` | Reads environment variables from a file (`KEY=VALUE`, each terminated by a NUL byte) |
| `--args-file PATH` | Appends arguments from a file (each terminated by a NUL byte) |
| `--stdout PATH`, `--stderr PATH` | Writes the standard output or the standard error of the module to a file |
| `--collector copying\|drc\|null` | Selects the garbage collector for Wasm GC objects (default `copying`) |

Without `--dir`, the directory of the module is available as `.` in addition to `/tmp` and, for components and adapted modules, `/root`.

### Limitations

* Renaming files, hard links, symbolic links and setting time stamps are not supported.
* The stack of the WebAssembly code is limited to 256 KiB.

## Ahead-of-time compilation

By default, _Hermit-WASM_ compiles a module at startup.
To avoid this, the module can be compiled ahead of time on the host with the [Wasmtime CLI](https://github.com/bytecodealliance/wasmtime).
The version of the CLI has to match the version of the `wasmtime` crate used by _Hermit-WASM_ (see `Cargo.lock`):
```sh
cargo install wasmtime-cli --version 50.0.5 --locked
wasmtime compile --target aarch64-unknown-hermit \
	-C collector=copying \
	-W concurrency-support=n,threads=n \
	target/wasm32-wasip1/release/wasm-test.wasm -o target/wasm32-wasip1/release/wasm-test.cwasm
```

The options adapt the result to the configuration of Wasmtime within _Hermit-WASM_:
`--target` selects the architecture and _Hermit_ as operating system,
`-C collector=copying` selects the default garbage collector of _Hermit-WASM_ and has to match its option `--collector`,
and _Hermit-WASM_ does not support threads and the concurrency support of the component model.
Otherwise, _Hermit-WASM_ rejects the file at startup.
_Hermit-WASM_ handles traps with hardware exceptions and guard pages, so these must not be disabled with `-O signals-based-traps=n` or `-O memory-guard-size=0`.

_Hermit-WASM_ detects precompiled files and runs them without compiling them again.
The Preview 1 adapter is not applied to precompiled modules. They use the built-in Preview 1 implementation, which supports fewer functions.
As _virtiofsd_ shares the directory `target/wasm32-wasip1/release` (see [Usage](#usage)), the precompiled file is available at `/root` and only the command line of Qemu changes:
```sh
qemu-system-aarch64 --enable-kvm -machine virt,gic-version=3 -cpu host \
	-smp 1 -m 1G -display none -serial stdio \
	-kernel hermit-loader-aarch64 \
	-device guest-loader,addr=0x48000000,initrd=target/aarch64-unknown-hermit/release/hermit-wasm \
	-append "-- /root/wasm-test.cwasm" \
	-chardev socket,id=char0,path=./vhostqemu \
	-device vhost-user-fs-pci,queue-size=1024,chardev=char0,tag=root \
	-object memory-backend-file,id=mem,size=1G,mem-path=/dev/shm,share=on \
	-numa node,memdev=mem
```

Precompiled files contain native code, which is not validated before execution. Therefore, only run files from trusted sources.

## Running a network service with WASI Preview 2

_Hermit-WASM_ detects the binary format at startup and runs WebAssembly components (`wasm32-wasip2`) with its WASI Preview 2 implementation. It supports TCP and UDP sockets as well as the name resolution, which uses the DNS servers passed via the kernel parameter `ip=`, e.g. `ip=10.0.5.3/24:10.0.5.1::::8.8.8.8` (or DHCP).

The example [_mini-httpd_](../mini-httpd) is a minimal, single-threaded HTTP server, which is based on `std::net` and listens on port 9975.

### Building

Build the server as WebAssembly component and _Hermit-WASM_ with the required drivers:

```sh
# build the server as WebAssembly component
cargo build --target wasm32-wasip2 --release -p mini-httpd
# build Hermit-WASM with virtio-fs and a virtio-net driver
cargo build -Zbuild-std=std,panic_abort --target aarch64-unknown-hermit --release -p hermit-wasm \
	--features hermit/pci,hermit/virtio-fs,hermit/dhcpv4,hermit/virtio-net,hermit/loader
```

The feature `hermit/pci` enables the support of PCI devices and `hermit/virtio-fs` the virtio-fs driver, which is used to load the component.
`hermit/dhcpv4` configures the network interface via DHCP.
`hermit/virtio-net` adds the network driver and `hermit/loader` is required to boot with the Hermit loader in Qemu.

### Starting the server

As described in [Usage](#usage), _virtiofsd_ shares a directory of the host with the guest.
In this case, the target directory of `wasm32-wasip2` is shared:

```sh
virtiofsd --socket-path=./vhostqemu --shared-dir ./target/wasm32-wasip2/release --announce-submounts --sandbox none --seccomp none --inode-file-handles=never
```

Download `hermit-loader-aarch64` from the [releases page](https://github.com/hermit-os/loader/releases) of the loader and start _Hermit-WASM_ in a second terminal.
Qemu gets a vhost-user-fs device with the tag `root`, which _Hermit_ mounts at `/root`, and the command line names the component to run.
virtio-fs requires the guest memory to be shared with _virtiofsd_.
Therefore, the guest memory is provided by `memory-backend-file`, whose `size` has to match the memory size `-m`.
Qemu's user-mode network provides an IP address via DHCP and forwards port 9975 of the host to the guest.

```sh
qemu-system-aarch64 --enable-kvm -machine virt,gic-version=3 -cpu host \
	-smp 1 -m 1G -display none -serial stdio \
	-kernel hermit-loader-aarch64 \
	-device guest-loader,addr=0x48000000,initrd=target/aarch64-unknown-hermit/release/hermit-wasm \
	-append "-- /root/mini-httpd.wasm" \
	-netdev user,id=net0,hostfwd=tcp::9975-:9975 \
	-device virtio-net-pci,netdev=net0,disable-legacy=on \
	-chardev socket,id=char0,path=./vhostqemu \
	-device vhost-user-fs-pci,queue-size=1024,chardev=char0,tag=root \
	-object memory-backend-file,id=mem,size=1G,mem-path=/dev/shm,share=on \
	-numa node,memdev=mem
```

As soon as the server prints `Now listening on port 9975`, it can be accessed from the host:

```sh
curl http://localhost:9975/
```

### Running axum

The example [_axum-example_](../axum-example) is a web server based on [axum](https://github.com/tokio-rs/axum) and [tokio](https://tokio.rs).
The networking support of tokio for `wasm32-wasip2` is unstable and has to be enabled explicitly:

```sh
cargo build -Zprofile-rustflags \
	--config 'profile.release.package.tokio.rustflags=["-Zcrate-attr=feature(wasip2)","--cfg","tokio_unstable"]' \
	--target wasm32-wasip2 --release -p axum-example
```

Build and start _Hermit-WASM_ as described above, but pass `/root/axum-example.wasm` instead of `/root/mini-httpd.wasm`.
As soon as the server prints `Testing axum...`, it can be accessed from the host:

```sh
curl http://localhost:9975/
curl http://localhost:9975/api/info
```

## Credits

A similar project is this area is [Hyperlight-Wasm](https://github.com/hyperlight-dev/hyperlight-wasm). As far as known, _Hyperlight-Wasm_ supports only _x86_ systems, while _Hermit-WASM_ is also running on _aarch64_ and _RISC-V_ processors.

## Licensing

Licensed under either of

 * Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

## Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

Hermit-WASM is being developed on [GitHub](https://github.com/hermit-os/kernel/tree/main/examples/hermit-wasm).
Create your own fork, send us a pull request, and chat with us on [Zulip](https://hermit.zulipchat.com/).
