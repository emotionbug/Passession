
use crate::LiveId;
use crate::event::HttpRequest;
use crate::event::{HttpError, NetworkResponseItem, NetworkResponse, HttpResponse};
use std::sync::mpsc::{Sender};

use windows::{
    core::*,
    Web::Http::{HttpClient, HttpStreamContent, HttpCompletionOption, HttpMethod, HttpRequestMessage},
    Foundation::Uri,
    Win32::System::WinRT::IBufferByteAccess,
    Storage::Streams::{DataWriter, Buffer, IBuffer, InputStreamOptions, InMemoryRandomAccessStream},
};

pub struct WindowsHttpSocket{}

fn send_response(sender: &Sender<NetworkResponseItem>, message: NetworkResponseItem) -> bool {
    if sender.send(message).is_err() {
        return false;
    }
    super::win32_app::post_ui_wake();
    true
}

impl WindowsHttpSocket{
                        
    pub fn open(request_id:LiveId, request: HttpRequest, response_sender:Sender<NetworkResponseItem>){
        // parse the url
        
        fn create_request(request: &HttpRequest) -> Result<HttpRequestMessage> {
            let uri = Uri::CreateUri(&request.url.as_str().into())?;
            let req = HttpRequestMessage::Create(&HttpMethod::Create(&request.method.to_string().into())?, &uri)?;
                        
            let headers_map = req.Headers()?;
            let mut content_type = None;
            for (key, values) in request.headers.iter() {
                for value in values {
                    match key.as_str(){
                        "Content-Type"=>{ // need to set this on content
                            content_type = Some(value);
                        }
                        _=>{
                            headers_map.Append(&key.into(), &value.into())?;
                        }
                    }
                }
            }
                        
            // lets set the body
            if let Some(body) = &request.body{
                let stream = InMemoryRandomAccessStream::new()?;
                let writer = DataWriter::CreateDataWriter(&stream.GetOutputStreamAt(0)?)?;
                // Write the bytes to the stream
                writer.WriteBytes(body)?;
                writer.StoreAsync()?.join()?;
                writer.FlushAsync()?.join()?;
                // Reset stream position to beginning
                stream.Seek(0)?;
                    
                // Create and set content
                let content = HttpStreamContent::CreateFromInputStream(&stream)?;
                                
                let headers_map = content.Headers()?;
                if let Some(content_type) = content_type{
                    headers_map.Append(&"Content-Type".into(), &content_type.into())?;
                }
                
                req.SetContent(&content)?;
            }
            
            Ok(req)
        }        
                
        fn read_buffer(buffer: &IBuffer) -> Result<Vec<u8>> {
            let len = buffer.Length()? as usize;
            if len == 0 {
                return Ok(Vec::new());
            }
            let access: IBufferByteAccess = buffer.cast()?;
            Ok(unsafe { std::slice::from_raw_parts(access.Buffer()?, len) }.to_vec())
        }

        fn run(request_id: LiveId, request: HttpRequest, sender: &Sender<NetworkResponseItem>) -> Result<()> {
            let client = HttpClient::new()?;
            let req = create_request(&request)?;
            let response = client.SendRequestWithOptionAsync(&req, HttpCompletionOption::ResponseHeadersRead)?.join()?;
            let content = response.Content()?;
            let reply = |body| HttpResponse {
                headers: Default::default(),
                metadata_id: request.metadata_id,
                status_code: 0,
                body,
            };
            let send = |response| send_response(sender, NetworkResponseItem { request_id, response });
            if !request.is_streaming {
                let buffer = content.ReadAsBufferAsync()?.join()?;
                send(NetworkResponse::HttpResponse(reply(Some(read_buffer(&buffer)?))));
                return Ok(());
            }

            let stream = content.ReadAsInputStreamAsync()?.join()?;
            let buffer = Buffer::Create(1024 * 1024)?;
            let capacity = buffer.Capacity()?;
            loop {
                let chunk = stream.ReadAsync(&buffer, capacity, InputStreamOptions::Partial)?.join()?;
                let bytes = read_buffer(&chunk)?;
                if bytes.is_empty() {
                    send(NetworkResponse::HttpStreamComplete(reply(None)));
                    return Ok(());
                }
                if !send(NetworkResponse::HttpStreamResponse(reply(Some(bytes)))) {
                    return Ok(());
                }
            }
        }

        // Wait for WinRT operations only on the request's dedicated worker.
        std::thread::spawn(move || {
            let metadata_id = request.metadata_id;
            if let Err(error) = run(request_id, request, &response_sender) {
                send_response(&response_sender, NetworkResponseItem {
                    request_id,
                    response: NetworkResponse::HttpRequestError(HttpError {
                        metadata_id,
                        message: error.to_string(),
                    }),
                });
            }
        });
    }
}