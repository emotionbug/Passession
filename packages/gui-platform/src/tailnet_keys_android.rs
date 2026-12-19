use super::{Result, decode_key};
use anyhow::Context;
use jni::objects::{JByteArray, JValue};

pub(super) fn load_or_create(identity: &str, has_state: bool) -> Result<[u8; 32]> {
    decode_key(call(identity, false, has_state)?)
}

pub(super) fn delete(identity: &str) -> Result<()> {
    call(identity, true, false).map(|_| ())
}

fn call(identity: &str, delete: bool, has_state: bool) -> Result<Vec<u8>> {
    let vm = makepad_android_state::get_java_vm()
        .context("Android Java VM is not available for secure storage")?;
    // A guard detaches threads we attach; no permanent JVM attachment leaks on
    // Tokio's blocking pool. Local refs are released even on a Java exception.
    let mut env = vm
        .attach_current_thread()
        .context("Cannot attach Android secure storage worker")?;
    let result = env.with_local_frame(16, |env| -> jni::errors::Result<Vec<u8>> {
        let activity = makepad_android_state::get_activity()
            .ok_or(jni::errors::Error::NullPtr("Android activity"))?;
        let namespace = env.new_string(identity)?;
        let value = env
            .call_method(
                activity.as_obj(),
                "psessTailnetKey",
                "(Ljava/lang/String;ZZ)[B",
                &[
                    JValue::Object(&namespace),
                    JValue::Bool(u8::from(delete)),
                    JValue::Bool(u8::from(has_state)),
                ],
            )?
            .l()?;
        if delete {
            return Ok(Vec::new());
        }
        let bytes = JByteArray::from(value);
        let key = env.convert_byte_array(&bytes);
        // Clear the Java heap copy before releasing the local frame. Only the
        // fixed-size key crosses JNI, never a JSON/string/base64 representation.
        let cleared = env.set_byte_array_region(&bytes, 0, &[0; 32]);
        match (key, cleared) {
            (Ok(key), Ok(())) => Ok(key),
            (Ok(mut key), Err(error)) => {
                use zeroize::Zeroize;
                key.zeroize();
                Err(error)
            }
            (Err(error), _) => Err(error),
        }
    });
    if env.exception_check().unwrap_or(true) {
        // In contrast to the general platform bridge, never describe/log a
        // credential exception. Provider messages may include sensitive data.
        let _ = env.exception_clear();
        anyhow::bail!(
            "Android Keystore access failed: unlock the device and retry; missing, invalidated or damaged existing keys are not replaced"
        );
    }
    result.context("Android secure key storage bridge failed")
}
