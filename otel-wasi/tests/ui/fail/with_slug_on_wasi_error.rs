use otel_wasi::{WithSlug, wasi_error};

fn main() {
    let error = wasi_error!("db-timeout", "connection lost");
    let _ = error.with_slug("http-timeout");
}
