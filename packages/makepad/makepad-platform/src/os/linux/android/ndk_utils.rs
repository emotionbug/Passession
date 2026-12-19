//! Raw JNI calls use the same 1.6 table requested by JNI_OnLoad.

// The caller supplies a live object on the current thread and C-promoted
// arguments matching the method signature. Names and signatures are ASCII.
macro_rules! call_method {
    ($call:ident, $env:expr, $obj:expr, $method:literal, $sig:literal $(, $arg:expr)* $(,)?) => {{
        let env = $env;
        let object = $obj;
        let class = ((**env).v1_6.GetObjectClass)(env, object);
        assert!(!class.is_null());
        let method = ((**env).v1_6.GetMethodID)(
            env,
            class,
            concat!($method, "\0").as_ptr().cast(),
            concat!($sig, "\0").as_ptr().cast(),
        );
        // Attached native threads have no Java return boundary to free locals.
        ((**env).v1_6.DeleteLocalRef)(env, class);
        assert!(!method.is_null());
        ((**env).v1_6.$call)(env, object, method $(, $arg)*)
    }};
}

pub(super) use call_method;
