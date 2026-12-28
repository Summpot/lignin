use napi_derive::napi;
lignin_ffi::export_handles!(
    napi,
    napi,
    napi(constructor),
    [napi],
    napi::Error,
    napi::Error::from_reason
);
