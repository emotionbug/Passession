use {
    std::sync::{Arc, Mutex, Weak},
    crate::{
        makepad_live_id::*,
        thread::SignalToUI,
        video::*,
        os::windows::win32_app::TRUE,
        windows::{
            core::{
                implement_decl,
                AgileReference,
                ComObject,
                IUnknown,
                PWSTR,
                GUID,
                HRESULT,
                PCWSTR,
                Ref,
            },
            Win32::System::Com::{
                CLSCTX_ALL,
                CoTaskMemFree,
                CoCreateInstance,
            },
            Win32::Media::MediaFoundation::{
                IMFSample,
                IMFMediaEvent,
                MFEnumDeviceSources,
                IMFActivate,
                MFCreateAttributes,
                IMFMediaSource,
                IMFMediaType,
                IMFSourceReader,
                IMFSourceReaderCallback,
                //IMF2DBuffer,
                IMFSourceReaderCallback_Impl,
                MFCreateSourceReaderFromMediaSource,
                MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
                MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                MF_READWRITE_DISABLE_CONVERTERS,
                MF_SOURCE_READER_FIRST_VIDEO_STREAM,
                MF_SOURCE_READER_ASYNC_CALLBACK,
                MF_MT_FRAME_SIZE,
                MF_MT_SUBTYPE,
                MF_MT_FRAME_RATE,
                MFVideoFormat_RGB24,
                MFVideoFormat_YUY2,
                MFVideoFormat_NV12,
                MFVideoFormat_MJPG,
            },
            Win32::Foundation::PROPERTYKEY,
            Win32::Media::Audio::{
                DEVICE_STATE,
                MMDeviceEnumerator,
                IMMNotificationClient_Impl,
                IMMNotificationClient,
                IMMDeviceEnumerator,
                EDataFlow,
                ERole
            },
        }
    },
};
#[allow(non_upper_case_globals)]
pub const MFVideoFormat_GRAY: GUID = GUID::from_u128(0x3030_3859_0000_0010_8000_00aa00389b71);

struct MfInput {
    destroy_after_update: bool,
    symlink: String,
    active: Option<Arc<SourceReaderConfig>>,
    desc: VideoInputDesc,
    reader_callback: ComObject<SourceReaderCallback>,
    source_reader: IMFSourceReader,
    media_types: Vec<MfMediaType>
}

impl MfInput {
    fn activate(&mut self, video_format: VideoFormat, callback: Arc<Mutex<Option<VideoInputFn>>>) {
        assert!(self.active.is_none());
        let source_reader = match AgileReference::new(&self.source_reader) {
            Ok(reader) => reader,
            Err(err) => {
                crate::warning!("Could not marshal the video source reader: {err}");
                return;
            }
        };
        let config = Arc::new(SourceReaderConfig { video_format, callback, source_reader });
        // The reader owns its callback. Keep the back-reference weak so dropping the
        // input releases the reader even if a worker is still delivering its last frame.
        *self.reader_callback.config.lock().unwrap() = Arc::downgrade(&config);
        self.active = Some(config);
        unsafe { // trigger first frame
            let mt = self.media_types.iter().find( | v | v.format_id == video_format.format_id).unwrap();
            //let desc = self.desc.formats.iter().find( | v | v.format_id == format_id).unwrap();
            self.source_reader.SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &mt.media_type).unwrap();
            self.source_reader.ReadSample(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0, None, None, None, None).unwrap();
        }
    }
}

struct MfMediaType {
    format_id: VideoFormatId,
    media_type: IMFMediaType
}

pub struct MediaFoundationAccess {
    pub video_input_cb: [Arc<Mutex<Option<VideoInputFn> > >; MAX_VIDEO_DEVICE_INDEX],
    inputs: Vec<MfInput>,
    _enumerator: IMMDeviceEnumerator,
    _change_listener: IMMNotificationClient
} 

impl MediaFoundationAccess {
    pub fn new(change_signal:SignalToUI) -> Arc<Mutex<Self >> {
        unsafe {
            //CoInitializeEx(None, COINIT_MULTITHREADED).unwrap();
            let change_listener: IMMNotificationClient = MediaFoundationChangeListener { change_signal: change_signal.clone() }.into();
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            enumerator.RegisterEndpointNotificationCallback(&change_listener).unwrap();
            
            let access = Arc::new(Mutex::new(Self {
                _enumerator: enumerator,
                _change_listener: change_listener,
                inputs: Default::default(),
                video_input_cb: Default::default()
            }));
            change_signal.set();
            access
        }
    }
    
    pub fn use_video_input(&mut self, inputs: &[(VideoInputId, VideoFormatId)]) {
        // enable these video capture devices / disabling others
        for (index, (input_id, format_id)) in inputs.iter().enumerate() {
            if let Some(input) = self.inputs.iter_mut().find( | v | v.desc.input_id == *input_id) {
                let video_format = input.desc.formats.iter().find(|f| f.format_id == *format_id).unwrap();
                if input.active.is_none() { // activate
                    input.activate(*video_format, self.video_input_cb[index].clone());
                }
            }
        }
        for input in &mut self.inputs {
            if input.active.is_some() && !inputs.iter().any(|v| v.0 == input.desc.input_id) {
                input.active = None;
            }
        }
    }
    
    pub fn get_updated_descs(&mut self) -> Vec<VideoInputDesc> {
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1).unwrap();
            let attributes = attributes.unwrap();
            attributes.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID
            ).unwrap();
            
            let mut activate: *mut Option<IMFActivate> = 0 as *mut _;
            let mut count = 0;
            MFEnumDeviceSources(&attributes, &mut activate, &mut count).unwrap();
            let devices = std::slice::from_raw_parts(activate, count as usize);
            
            for input in &mut self.inputs {
                input.destroy_after_update = true;
            }
            
            for i in 0..count as usize {
                if let Some(device) = &devices[i] {
                    
                    let mut name_str = PWSTR(0 as *mut _);
                    let mut name_len = 0;
                    device.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut name_str, &mut name_len,).unwrap();
                    let name = name_str.to_string().unwrap();
                    CoTaskMemFree(Some(name_str.0 as *const _));
                    
                    let mut symlink_str = PWSTR(0 as *mut _);
                    let mut symlink_len = 0;
                    device.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, &mut symlink_str, &mut symlink_len,).unwrap();
                    let symlink = symlink_str.to_string().unwrap();
                    CoTaskMemFree(Some(symlink_str.0 as *const _));
                    
                    // ok so.. if our symlink is already in devices, skip here
                    if let Some(input) = self.inputs.iter_mut().find( | v | v.symlink == symlink) {
                        input.destroy_after_update = false;
                        continue;
                    }
                    
                    // lets enumerate formats
                    let mut attributes = None;
                    MFCreateAttributes(&mut attributes, 2).unwrap();
                    let attributes = attributes.unwrap();
                    attributes.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, TRUE.0 as u32).unwrap();
                    
                    let reader_callback = ComObject::new(SourceReaderCallback {
                        config: Mutex::new(Weak::new()),
                    });
                    attributes.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, reader_callback.as_interface::<IUnknown>()).unwrap();
                    
                    let mut formats = Vec::new();
                    let mut media_types = Vec::new();
                    let source: IMFMediaSource = device.ActivateObject().unwrap();
                    let source_reader = MFCreateSourceReaderFromMediaSource(&source, &attributes).unwrap();
                    let mut index = 0;
                    
                    while let Ok(media_type) = source_reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, index) {
                        let format_guid = media_type.GetGUID(&MF_MT_SUBTYPE).unwrap();
                        let frame_size = media_type.GetUINT64(&MF_MT_FRAME_SIZE).unwrap();
                        let height = frame_size & 0xffff_ffff;
                        let width = frame_size >> 32;
                        let frame_rate = media_type.GetUINT64(&MF_MT_FRAME_RATE).unwrap();
                        let frame_rate = (frame_rate >> 32) as f64 / ((frame_rate & 0xffffffff)as f64);
                        
                        #[allow(non_upper_case_globals)]
                        let pixel_format = match format_guid {
                            MFVideoFormat_RGB24 => VideoPixelFormat::RGB24,
                            MFVideoFormat_YUY2 => VideoPixelFormat::YUY2,
                            MFVideoFormat_NV12 => VideoPixelFormat::NV12,
                            MFVideoFormat_GRAY => VideoPixelFormat::GRAY,
                            MFVideoFormat_MJPG => VideoPixelFormat::MJPEG,
                            guid => VideoPixelFormat::Unsupported(guid.data1)
                        };
                        
                        let format_id = LiveId::from_str(&format!("{} {} {} {:?}", width, height, frame_rate, pixel_format)).into();
                        media_types.push(MfMediaType {
                            media_type,
                            format_id
                        });
                        formats.push(VideoFormat {
                            format_id,
                            width: width as usize,
                            height: height as usize,
                            pixel_format,
                            frame_rate:Some(frame_rate)
                        });
                        
                        index += 1;
                    }
                    self.inputs.push(MfInput {
                        reader_callback,
                        active: None,
                        destroy_after_update: false,
                        desc: VideoInputDesc {
                            input_id: LiveId::from_str(&symlink).into(),
                            name,
                            formats
                        },
                        symlink,
                        media_types,
                        source_reader,
                    })
                }
            }
            
            let mut index = 0;
            while index < self.inputs.len() {
                if self.inputs[index].destroy_after_update {
                    self.inputs.remove(index);
                }
                else {
                    index += 1;
                }
            }
        }
        let mut out = Vec::new();
        for input in &self.inputs {
            out.push(input.desc.clone());
        }
        out
    }
}


struct SourceReaderConfig {
    video_format: VideoFormat,
    callback: Arc<Mutex<Option<VideoInputFn>>>,
    // Media Foundation delivers samples on worker threads, not the creating apartment.
    source_reader: AgileReference<IMFSourceReader>,
}

struct SourceReaderCallback {
    config: Mutex<Weak<SourceReaderConfig>>,
}
implement_decl! { impl SourceReaderCallback as SourceReaderCallback_Impl: [IMFSourceReaderCallback] }

impl IMFSourceReaderCallback_Impl for SourceReaderCallback_Impl {
    fn OnReadSample(
        &self,
        _hrstatus: HRESULT,
        _dwstreamindex: u32,
        _dwstreamflags: u32,
        _lltimestamp: i64,
        psample: Ref<'_, IMFSample>
    ) -> crate::windows::core::Result<()> {
        let Some(config) = self.config.lock().unwrap().upgrade() else {
            return Ok(());
        };
        unsafe {
            if let Some(sample) = psample.as_ref() {
                if let Ok(buffer) = sample.GetBufferByIndex(0) {
                    if let Some(cb) = &mut *config.callback.lock().unwrap() {
                        let mut ptr = std::ptr::null_mut();
                        let mut len = 0;
                        if buffer.Lock(&mut ptr, None, Some(&mut len)).is_ok() {
                            let data = std::slice::from_raw_parts(ptr.cast::<u32>(), len as usize >> 2);
                            cb(VideoBufferRef {
                                format: config.video_format,
                                data: VideoBufferRefData::U32(data),
                            });
                            buffer.Unlock()?;
                        }
                    }
                }
            }
            let reader = config.source_reader.resolve()?;
            drop(config);
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0, None, None, None, None,
            )?;
        }
        
        Ok(())
    }
    
    fn OnFlush(&self, _dwstreamindex: u32) -> crate::windows::core::Result<()> {
        Ok(())
    }
    
    fn OnEvent(
        &self,
        _dwstreamindex: u32,
        _pevent: Ref<'_, IMFMediaEvent>
    ) -> crate::windows::core::Result<()> {
        Ok(())
    }
}

struct MediaFoundationChangeListener {
    change_signal: SignalToUI
}
implement_decl! { impl MediaFoundationChangeListener as MediaFoundationChangeListener_Impl: [IMMNotificationClient] }

impl IMMNotificationClient_Impl for MediaFoundationChangeListener_Impl {
    fn OnDeviceStateChanged(&self, _pwstrdeviceid: &PCWSTR, _dwnewstate: DEVICE_STATE) -> crate::windows::core::Result<()> {
        self.change_signal.set();
        Ok(())
    }
    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> crate::windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> crate::windows::core::Result<()> {
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, _flow: EDataFlow, _role: ERole, _pwstrdefaultdeviceid: &crate::windows::core::PCWSTR) -> crate::windows::core::Result<()> {
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _pwstrdeviceid: &PCWSTR, _key: &PROPERTYKEY) -> crate::windows::core::Result<()> {
        Ok(())
    }
    
}
