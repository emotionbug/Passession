use super::{Result, decode_key};
use anyhow::Context;
use jni::{Env, JValue, JavaVM, errors::Error, jni_sig, jni_str, objects::JByteArray};

pub(super) fn load_or_create(identity: &str, has_state: bool) -> Result<[u8; 32]> {
    decode_key(call(identity, false, has_state)?)
}

pub(super) fn delete(identity: &str) -> Result<()> {
    call(identity, true, false).map(|_| ())
}

fn call(identity: &str, delete: bool, has_state: bool) -> Result<Vec<u8>> {
    let vm = JavaVM::singleton().context("Android Java VM is not available for secure storage")?;
    // Pop the local frame and detach any newly attached Tokio blocking worker.
    let result = vm.attach_current_thread_for_scope(|env| {
        let result = access(env, identity, delete, has_state);
        // Clear before jni can capture the exception message and stack trace.
        // Never describe or log a credential provider's exception.
        if env.exception_check() {
            env.exception_clear();
            return Err(Error::JavaException);
        }
        result
    });
    match result {
        Err(Error::JavaException | Error::CaughtJavaException { .. }) => anyhow::bail!(
            "Android Keystore access failed: unlock the device and retry; missing, invalidated or damaged existing keys are not replaced"
        ),
        result => result.context("Android secure key storage bridge failed"),
    }
}

fn access(
    env: &mut Env,
    identity: &str,
    delete: bool,
    has_state: bool,
) -> jni::errors::Result<Vec<u8>> {
    let activity =
        makepad_android_state::get_activity().ok_or(Error::NullPtr("Android activity"))?;
    let namespace = env.new_string(identity)?;
    let value = env
        .call_method(
            activity.as_obj(),
            jni_str!("psessTailnetKey"),
            jni_sig!("(Ljava/lang/String;ZZ)[B"),
            &[
                JValue::Object(&namespace),
                JValue::Bool(delete),
                JValue::Bool(has_state),
            ],
        )?
        .l()?;
    if delete {
        return Ok(Vec::new());
    }
    let bytes = JByteArray::cast_local(env, value)?;
    let key = env.convert_byte_array(&bytes);
    // Clear the Java heap copy before releasing the local frame. Only the
    // fixed-size key crosses JNI, never a JSON/string/base64 representation.
    let cleared = bytes.set_region(env, 0, &[0; 32]);
    match (key, cleared) {
        (Ok(key), Ok(())) => Ok(key),
        (Ok(mut key), Err(error)) => {
            use zeroize::Zeroize;
            key.zeroize();
            Err(error)
        }
        (Err(error), _) => Err(error),
    }
}
