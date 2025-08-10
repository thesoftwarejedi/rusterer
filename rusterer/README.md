# rusterer

**Sparing this sentence, this entire program and documentation is written by Windsurf AI w/ model gpt5 (low reasoning).**

A Rust web server that executes uploaded Rust programs entirely in memory using WebAssembly (WASI) with Wasmtime. No files are written to disk; modules are kept in memory and instantiated on demand.

## Why WASM/WASI?
Executing arbitrary native ELF/Mach-O binaries in-memory safely is extremely complex and OS-specific. WebAssembly with WASI provides a safe, portable sandbox that supports in-memory instantiation and calling of exported functions (true in-memory execution) with fuel-based limits.

## Interface
Rusterer supports two entry styles:

- Simple: export `rusterer_entry: func() -> i32` or `_start: func()`.
- Structured (preferred): pass and return a complex struct, encoded as JSON, via linear memory with this ABI:
  - Exports required: `memory`, `alloc(len: i32) -> i32`, `dealloc(ptr: i32, len: i32)`, `rusterer_entry(ptr: i32, len: i32) -> i64`.
  - Host writes JSON request at `ptr..ptr+len` (allocated via `alloc`).
  - `rusterer_entry` returns `(out_ptr | (out_len << 32))` packed in a 64-bit int.
  - Host reads `out_len` bytes at `out_ptr`, parses JSON, and calls `dealloc` on both input and output buffers.

## API
- GET `/health` → `{ status: "ok" }`
- GET `/modules` → `[{ id, name, size_bytes }]`
- POST `/upload/{name}` (octet-stream body) → `{ id, name, size_bytes, exports, overwritten }`
- POST `/exec/{name}` (application/json body) → `{ id, exit_code, output? }` or `{ error }`
  - Back-compat: `POST /execute/{id}` still works.

## Run
```
cargo run
# Server at 127.0.0.1:8080
```

## Example: Build a structured guest program
Create a Rust WASI library and compile to `wasm32-wasi`:

```bash
# Ensure target is installed
rustup target add wasm32-wasi

# Create a temp guest crate
mkdir -p /tmp/rusterer-guest/src
cat > /tmp/rusterer-guest/Cargo.toml <<'EOF'
[package]
name = "rusterer_guest"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
EOF

cat > /tmp/rusterer-guest/src/lib.rs <<'EOF'
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct Input {
    name: String,
    count: u32,
    tags: Vec<String>,
}

#[derive(Serialize)]
struct Output {
    message: String,
    doubled: u32,
    tag_count: usize,
}

#[no_mangle]
pub extern "C" fn alloc(len: i32) -> i32 {
    let mut buf = Vec::<u8>::with_capacity(len as usize);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr as i32
}

#[no_mangle]
pub extern "C" fn dealloc(ptr: i32, len: i32) {
    unsafe { let _ = Vec::<u8>::from_raw_parts(ptr as *mut u8, len as usize, len as usize); }
}

#[no_mangle]
pub extern "C" fn rusterer_entry(ptr: i32, len: i32) -> i64 {
    // SAFETY: host guarantees ptr/len valid and initialized
    let input_bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
    let input: Input = match serde_json::from_slice(input_bytes) {
        Ok(v) => v,
        Err(_) => return 0, // signal no output
    };

    let out = Output {
        message: format!("Hello, {}!", input.name),
        doubled: input.count * 2,
        tag_count: input.tags.len(),
    };
    let out_bytes = serde_json::to_vec(&out).unwrap();

    // Allocate and copy out JSON
    let out_len = out_bytes.len() as i32;
    let out_ptr = alloc(out_len);
    unsafe { std::ptr::copy_nonoverlapping(out_bytes.as_ptr(), out_ptr as *mut u8, out_bytes.len()); }

    // Pack (ptr,len) into i64: ptr in low 32, len in high 32
    (out_ptr as i64) | ((out_len as i64) << 32)
}
EOF

# Build WASM
cargo build --target wasm32-wasi --release --manifest-path /tmp/rusterer-guest/Cargo.toml
WASM=/tmp/rusterer-guest/target/wasm32-wasi/release/rusterer_guest.wasm

# Upload with a name (overwrites if it already exists)
curl -s -X POST \
  -H 'Content-Type: application/octet-stream' \
  --data-binary @"$WASM" \
  http://127.0.0.1:8080/upload/guest1 | jq

# List modules (now includes names)
curl -s http://127.0.0.1:8080/modules | jq

# Execute by name with structured input
curl -s -X POST http://127.0.0.1:8080/exec/guest1 \
  -H 'Content-Type: application/json' \
  -d '{"name":"Dana","count":21,"tags":["alpha","beta"]}' | jq
```

Expected execute response:
```
{ "id": 1, "exit_code": 0, "output": { "message": "Hello, Dana!", "doubled": 42, "tag_count": 2 } }
```
Server logs will show any guest `println!` output (inherited stdout/stderr).

## Named modules
- Upload to a specific name via `POST /upload/{name}` where `{name}` matches `[A-Za-z0-9_-]+`.
- Re-uploading to the same name overwrites the existing module bytes at that name and returns `{ overwritten: true }`.
- Execute via `POST /exec/{name}`. Numeric `id` execution remains available at `POST /execute/{id}` for backward compatibility.

## Security
- Wasmtime sandbox with WASI, no preopened dirs, no network by default.
- Inherit only stdout/stderr. Extend with `stdin` pipes or capability-based preopens if needed.
- For tighter bounds, consider enabling fuel and adding store fuel before calls (requires wasmtime config supporting fuel).

## Notes
- If you must support native ELF/Mach-O in-memory execution, that requires a custom loader, relocations, signal/ABI handling, syscall mediation, and robust sandboxing (e.g., seccomp/jail/VM). WASM is the pragmatic and secure approach.
