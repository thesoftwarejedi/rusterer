use actix_web::{web, App, HttpResponse, HttpServer, Responder};
use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use log::{error, info};
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use wasmtime::{Engine, Instance, Linker, Module, Store};
use wasmtime_wasi::{add_to_linker, WasiCtx, WasiCtxBuilder};

// Interface: modules must export either `rusterer_entry` (preferred) or `_start`.
// - rusterer_entry: `extern "C" fn rusterer_entry() -> i32`
// - _start (WASI): default entry, no args, no return. Exit code via proc_exit.

#[derive(Clone)]
struct UploadedModule {
    bytes: Arc<Vec<u8>>,
}

#[derive(Serialize)]
struct ModuleInfo {
    id: usize,
    name: String,
    size_bytes: usize,
}

// ABI helpers for complex struct passing via linear memory
// Guest must export:
//   - memory
//   - alloc(len: i32) -> i32
//   - dealloc(ptr: i32, len: i32)
//   - rusterer_entry(ptr: i32, len: i32) -> i64  // returns (out_ptr | (out_len<<32))
fn call_entry_with_payload(
    mut store: Store<WasiCtx>,
    instance: Instance,
    input: &JsonValue,
) -> Result<(i32, Option<JsonValue>)> {
    let memory = instance
        .get_memory(&mut store, "memory")
        .ok_or_else(|| anyhow!("guest did not export memory"))?;

    let alloc = instance
        .get_typed_func::<i32, i32>(&mut store, "alloc")
        .context("missing alloc(i32)->i32")?;
    let dealloc = instance
        .get_typed_func::<(i32, i32), ()>(&mut store, "dealloc")
        .context("missing dealloc(i32,i32)")?;
    let entry = instance
        .get_typed_func::<(i32, i32), i64>(&mut store, "rusterer_entry")
        .context("missing rusterer_entry(i32,i32)->i64")?;

    let bytes = serde_json::to_vec(input).context("serialize input JSON")?;
    let len = bytes.len() as i32;
    let ptr = alloc.call(&mut store, len).context("alloc failed")?;
    memory.write(&mut store, ptr as usize, &bytes).context("write guest memory failed")?;

    let packed = entry.call(&mut store, (ptr, len)).context("entry call failed")?;
    // free input buffer
    dealloc.call(&mut store, (ptr, len)).ok();

    let out_ptr = (packed & 0xFFFF_FFFF) as i32;
    let out_len = (packed >> 32) as i32;

    if out_ptr == 0 || out_len <= 0 {
        return Ok((0, None));
    }

    let mut out = vec![0u8; out_len as usize];
    memory
        .read(&mut store, out_ptr as usize, &mut out)
        .context("read guest memory failed")?;
    // free output buffer
    dealloc.call(&mut store, (out_ptr, out_len)).ok();

    let json: JsonValue = serde_json::from_slice(&out).context("parse guest JSON output")?;
    Ok((0, Some(json)))
}

struct AppState {
    engine: Engine,
    modules: Mutex<Vec<UploadedModule>>, // id-indexed storage
    names: Mutex<HashMap<String, usize>>, // name -> id
}

#[derive(Serialize)]
struct UploadResponse {
    id: usize,
    name: String,
    size_bytes: usize,
    exports: Vec<String>,
    overwritten: bool,
}

#[derive(Serialize)]
struct ExecResponse {
    id: usize,
    exit_code: i32,
    output: Option<JsonValue>,
}

fn build_wasi() -> WasiCtx {
    // Inherit host stdio and no preopens for safety
    WasiCtxBuilder::new()
        .inherit_stdout()
        .inherit_stderr()
        .build()
}

fn instantiate(module_bytes: &[u8], engine: &Engine) -> Result<(Store<WasiCtx>, Instance, Vec<String>)> {
    let module = Module::from_binary(engine, module_bytes).context("invalid WASM module")?;

    let wasi_ctx = build_wasi();
    let mut store = Store::new(engine, wasi_ctx);
    let mut linker: Linker<WasiCtx> = Linker::new(engine);
    add_to_linker(&mut linker, |cx| cx).context("linking WASI failed")?;

    let instance = linker
        .instantiate(&mut store, &module)
        .context("failed to instantiate module")?;

    let exports = module
        .exports()
        .map(|e| e.name().to_string())
        .collect::<Vec<_>>();

    Ok((store, instance, exports))
}

fn call_entry(mut store: Store<WasiCtx>, instance: Instance, exports: &[String]) -> Result<i32> {
    // Prefer custom entry `rusterer_entry` returning i32
    if exports.iter().any(|e| e == "rusterer_entry") {
        let func = instance
            .get_typed_func::<(), i32>(&mut store, "rusterer_entry")
            .context("export `rusterer_entry` has wrong type or not found")?;
        let code = func.call(&mut store, ()).context("calling rusterer_entry failed")?;
        return Ok(code);
    }

    // Fallback to `_start` per WASI
    if exports.iter().any(|e| e == "_start") {
        let func = instance
            .get_typed_func::<(), ()>(&mut store, "_start")
            .context("export `_start` has wrong type or not found")?;
        func.call(&mut store, ()).map_err(|e| anyhow!(e)).context("calling _start failed")?;
        return Ok(0);
    }

    Err(anyhow!("no suitable entrypoint: expected `rusterer_entry` or `_start`"))
}

async fn health() -> impl Responder {
    HttpResponse::Ok().json(serde_json::json!({"status":"ok"}))
}

fn validate_name(name: &str) -> bool {
    // Allow alnum, underscore and hyphen only
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

async fn upload_named(path: web::Path<String>, data: Bytes, state: web::Data<AppState>) -> impl Responder {
    let name = path.into_inner();
    if !validate_name(&name) {
        return HttpResponse::BadRequest().json(serde_json::json!({"error":"invalid name; use [A-Za-z0-9_-]+"}));
    }
    let bytes = data.to_vec();
    // Validate module quickly
    let module = match Module::from_binary(&state.engine, &bytes) {
        Ok(m) => m,
        Err(e) => return HttpResponse::BadRequest().json(serde_json::json!({"error": format!("invalid wasm: {}", e)})),
    };

    let exports = module
        .exports()
        .map(|e| e.name().to_string())
        .collect::<Vec<_>>();

    let mut modules = state.modules.lock().unwrap();
    let mut names = state.names.lock().unwrap();
    let overwritten;
    let id = if let Some(&idx) = names.get(&name) {
        modules[idx] = UploadedModule { bytes: Arc::new(bytes) };
        overwritten = true;
        idx
    } else {
        let new_id = modules.len();
        modules.push(UploadedModule { bytes: Arc::new(bytes) });
        names.insert(name.clone(), new_id);
        overwritten = false;
        new_id
    };

    HttpResponse::Ok().json(UploadResponse { id, name, size_bytes: modules[id].bytes.len(), exports, overwritten })
}

async fn list_modules(state: web::Data<AppState>) -> impl Responder {
    let modules = state.modules.lock().unwrap();
    let names = state.names.lock().unwrap();
    // Build reverse map id->name (first name wins if multiple mapped erroneously)
    let mut id_to_name: HashMap<usize, String> = HashMap::new();
    for (n, &id) in names.iter() {
        id_to_name.entry(id).or_insert_with(|| n.clone());
    }
    let infos: Vec<ModuleInfo> = modules
        .iter()
        .enumerate()
        .map(|(i, m)| ModuleInfo { id: i, name: id_to_name.get(&i).cloned().unwrap_or_else(|| format!("id-{}", i)), size_bytes: m.bytes.len() })
        .collect();
    HttpResponse::Ok().json(infos)
}

async fn execute_by_id(path: web::Path<usize>, state: web::Data<AppState>, body: web::Json<JsonValue>) -> HttpResponse {
    let id = path.into_inner();
    let module = {
        let modules = state.modules.lock().unwrap();
        modules.get(id).cloned()
    };

    let Some(module) = module else {
        return HttpResponse::NotFound().json(serde_json::json!({"error":"module not found"}));
    };

    match instantiate(&module.bytes, &state.engine) {
        Ok((store, instance, exports)) => {
            // Prefer structured entry; if not present, fallback to no-arg entry
            if exports.iter().any(|e| e == "rusterer_entry") && exports.iter().any(|e| e == "alloc") {
                match call_entry_with_payload(store, instance, &body.into_inner()) {
                    Ok((_code, output)) => HttpResponse::Ok().json(ExecResponse { id, exit_code: 0, output }),
                    Err(e) => HttpResponse::BadRequest().json(serde_json::json!({"error": e.to_string()})),
                }
            } else {
                let result = call_entry(store, instance, &exports);
                match result {
                    Ok(code) => HttpResponse::Ok().json(ExecResponse { id, exit_code: code, output: None }),
                    Err(e) => HttpResponse::InternalServerError().json(serde_json::json!({"error": e.to_string()})),
                }
            }
        }
        Err(e) => {
            error!("instantiate error: {}", e);
            HttpResponse::BadRequest().json(serde_json::json!({"error": e.to_string()}))
        }
    }
}

async fn execute_by_name(path: web::Path<String>, state: web::Data<AppState>, body: web::Json<JsonValue>) -> HttpResponse {
    let name = path.into_inner();
    let id_opt = {
        let names = state.names.lock().unwrap();
        names.get(&name).cloned()
    };
    let Some(id) = id_opt else {
        return HttpResponse::NotFound().json(serde_json::json!({"error":"module not found"}));
    };
    execute_by_id(web::Path::from(id), state, body).await
}

#[actix_web::main]
async fn main() -> Result<()> {
    simple_logger::init_with_level(log::Level::Info).ok();

    let engine = Engine::default();

    let state = web::Data::new(AppState {
        engine,
        modules: Mutex::new(Vec::new()),
        names: Mutex::new(HashMap::new()),
    });

    info!("Starting rusterer on 127.0.0.1:8080");

    HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .route("/health", web::get().to(health))
            .route("/modules", web::get().to(list_modules))
            // Named upload (overwrites existing name)
            .route("/upload/{name}", web::post().to(upload_named))
            // Back-compat id-based upload retained at /upload? No body param for name, so removed; prefer named upload.
            // Execute by numeric id (back-compat)
            .route("/execute/{id}", web::post().to(execute_by_id))
            // Execute by name
            .route("/exec/{name}", web::post().to(execute_by_name))
    })
    .bind(("127.0.0.1", 8080))?
    .run()
    .await?;

    Ok(())
}
