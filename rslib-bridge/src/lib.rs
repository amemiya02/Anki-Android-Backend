#![allow(clippy::missing_safety_doc)]

use std::{
    any::Any,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::OnceLock,
};

use anki::{
    backend::{init_backend, Backend},
    error::Result,
};
use anki_proto::{
    backend::{backend_error, BackendError},
    generic::Int64,
};
use jni::{
    errors::ThrowRuntimeExAndDefault,
    objects::{Global, JByteArray, JClass, JObject},
    sys::{jint, jlong},
    Env, EnvUnowned,
};
use prost::Message;

mod logging;

static BYTE_ARRAY_CLASS: OnceLock<Global<JClass<'static>>> = OnceLock::new();

#[no_mangle]
pub unsafe extern "C" fn Java_net_ankiweb_rsdroid_NativeMethods_openBackend<'l>(
    mut env: EnvUnowned<'l>,
    _: JClass,
    args: JByteArray,
) -> JObject<'l> {
    logging::setup_logging();

    env.with_env(|env| -> jni::errors::Result<JObject<'l>> {
        let input = env.convert_byte_array(&args)?;
        Ok(with_packed_result(env, || {
            init_backend(&input)
                .map(|backend| {
                    let backend_ptr = Box::into_raw(Box::new(backend)) as i64;
                    Int64 { val: backend_ptr }.encode_to_vec()
                })
                .map_err(|err| {
                    BackendError {
                        message: err,
                        kind: backend_error::Kind::InvalidInput as i32,
                        ..Default::default()
                    }
                    .encode_to_vec()
                })
        }))
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

#[no_mangle]
pub unsafe extern "C" fn Java_net_ankiweb_rsdroid_NativeMethods_closeBackend(
    _env: EnvUnowned,
    _: JClass,
    args: jlong,
) {
    let raw = args as *mut Backend;
    if raw.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        drop(Box::from_raw(raw));
    }));
}

#[no_mangle]
pub unsafe extern "C" fn Java_net_ankiweb_rsdroid_NativeMethods_runMethodRaw<'l>(
    mut env: EnvUnowned<'l>,
    _: JClass,
    backend_ptr: jlong,
    service: jint,
    method: jint,
    args: JByteArray,
) -> JObject<'l> {
    let Some(backend) = to_backend(backend_ptr) else {
        return env
            .with_env(|env| -> jni::errors::Result<JObject<'l>> {
                let err = BackendError {
                    message: "backend handle is null or closed".into(),
                    kind: backend_error::Kind::InvalidInput as i32,
                    ..Default::default()
                }
                .encode_to_vec();
                Ok(pack_result(Err(err), env))
            })
            .resolve::<ThrowRuntimeExAndDefault>();
    };
    let service: u32 = service as u32;
    let method: u32 = method as u32;
    env.with_env(|env| -> jni::errors::Result<JObject<'l>> {
        let input = env.convert_byte_array(&args)?;
        Ok(with_packed_result(env, || {
            backend.run_service_method(service, method, &input)
        }))
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// Shared reference only: Kotlin calls `runMethodRaw` concurrently under a read
/// lock (`ReentrantReadWriteLock.read`), so producing `&mut Backend` is UB.
unsafe fn to_backend(ptr: jlong) -> Option<&'static Backend> {
    (ptr as *const Backend).as_ref()
}

macro_rules! null_on_error {
    ($arg:expr) => {
        match ($arg) {
            Ok(ok) => ok,
            Err(_) => return JObject::null(),
        }
    };
}

/// Run provided func and pack result into jarray. Catches panics.
fn with_packed_result<'l, F>(env: &mut Env<'l>, func: F) -> JObject<'l>
where
    F: FnOnce() -> Result<Vec<u8>, Vec<u8>>,
{
    let result = match catch_unwind(AssertUnwindSafe(func)) {
        Ok(result) => result,
        Err(panic) => Err(panic_to_backend_error(panic).encode_to_vec()),
    };
    pack_result(result, env)
}

/// Pack Result<okBytes, errBytes> into jArray[okBytes, null] | jarray[null, errBytes] | null
/// Null returned in case conversion to a jbyteArray fails (eg low mem),
fn pack_result<'l>(result: Result<Vec<u8>, Vec<u8>>, env: &mut Env<'l>) -> JObject<'l> {
    let byte_array_class = if let Some(cached) = BYTE_ARRAY_CLASS.get() {
        cached
    } else {
        let local = null_on_error!(env.find_class(jni::jni_str!("[B")));
        let global = null_on_error!(env.new_global_ref(local));
        let _ = BYTE_ARRAY_CLASS.set(global);
        match BYTE_ARRAY_CLASS.get() {
            Some(cached) => cached,
            None => return JObject::null(),
        }
    };
    // create the outer 2-element array; elements default to null
    let outer_array = null_on_error!(env.new_object_array(2, byte_array_class, JObject::null()));
    // pack return/error into bytearrays
    match result {
        Ok(msg) => {
            let bytes = null_on_error!(env.byte_array_from_slice(&msg));
            null_on_error!(outer_array.set_element(env, 0, bytes));
        }
        Err(err) => {
            let bytes = null_on_error!(env.byte_array_from_slice(&err));
            null_on_error!(outer_array.set_element(env, 1, bytes));
        }
    };
    outer_array.into()
}

fn panic_to_backend_error(panic: Box<dyn Any + Send>) -> BackendError {
    let message = match panic.downcast_ref::<&'static str>() {
        Some(msg) => *msg,
        None => match panic.downcast_ref::<String>() {
            Some(msg) => msg.as_str(),
            None => "unknown panic",
        },
    }
    .to_string();
    BackendError {
        kind: backend_error::Kind::AnkidroidPanicError as i32,
        message,
        ..Default::default()
    }
}
