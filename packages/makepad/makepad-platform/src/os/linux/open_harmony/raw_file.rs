use napi_ohos::{bindgen_prelude::Object, JsValue};
use ohos_sys::rawfile::{
    raw_file::{
        OH_ResourceManager_CloseRawFile, OH_ResourceManager_GetRawFileSize,
        OH_ResourceManager_ReadRawFile,
    },
    raw_file_manager::{
        NativeResourceManager, OH_ResourceManager_InitNativeResourceManager,
        OH_ResourceManager_OpenRawFile, OH_ResourceManager_ReleaseNativeResourceManager,
    },
};
use std::io::{Error, ErrorKind, Result};

pub struct RawFileMgr {
    native_resource_manager: *mut NativeResourceManager,
}

impl RawFileMgr {
    pub fn new(res_mgr: Object<'_>) -> napi_ohos::Result<Self> {
        // The N-API and ResourceManager crates name the same opaque handles separately.
        let native_resource_manager = unsafe {
            OH_ResourceManager_InitNativeResourceManager(
                res_mgr.value().env.cast(),
                res_mgr.raw().cast(),
            )
        };
        if native_resource_manager.is_null() {
            return Err(napi_ohos::Error::from_reason(
                "Failed to initialize native resource manager",
            ));
        }
        Ok(Self { native_resource_manager })
    }

    pub fn read_to_end<S: AsRef<str>>(&mut self, path: S, buf: &mut Vec<u8>) -> Result<usize> {
        let path_cstring = std::ffi::CString::new(path.as_ref())?;
        let raw_file = unsafe {
            OH_ResourceManager_OpenRawFile(self.native_resource_manager, path_cstring.as_ptr())
        };
        if raw_file.is_null() {
            let msg = format!("open file {} failed", path.as_ref());
            return Err(Error::new(ErrorKind::NotConnected, msg));
        }
        let file_length = unsafe { OH_ResourceManager_GetRawFileSize(raw_file) };
        if file_length <= 0 {
            unsafe { OH_ResourceManager_CloseRawFile(raw_file) };
            buf.clear();
            return Ok(0);
        }
        buf.resize(file_length as usize, 0);
        let count = unsafe {
            OH_ResourceManager_ReadRawFile(raw_file, buf.as_mut_ptr().cast(), buf.len())
        };
        unsafe { OH_ResourceManager_CloseRawFile(raw_file) };
        let count = usize::try_from(count).map_err(|_| Error::other("Failed to read raw file"))?;
        buf.truncate(count);
        Ok(count)
    }
}

impl Drop for RawFileMgr {
    fn drop(&mut self) {
        unsafe {
            OH_ResourceManager_ReleaseNativeResourceManager(self.native_resource_manager);
        }
    }
}
