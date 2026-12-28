use napi_derive::napi;
lignin_ffi::export_handles!(
    napi,
    napi,
    napi(constructor),
    [napi],
    napi::Error,
    napi::Error::from_reason
);

use lignin_ffi::bind_views;
lignin_ffi::export_views!(bind_views [napi,napi,napi,napi,napi::Error,napi::Error::from_reason]);
