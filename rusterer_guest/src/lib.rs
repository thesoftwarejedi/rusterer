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
