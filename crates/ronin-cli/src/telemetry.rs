//! OpenTelemetry trace export over OTLP/HTTP (protobuf), for Jaeger, Tempo, Honeycomb, Datadog
//! or any collector.
//!
//! Off unless an endpoint is set: `--otlp-endpoint` / `RONIN_OTLP_ENDPOINT`, or the standard
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` / `OTEL_EXPORTER_OTLP_ENDPOINT`. Auth headers come from
//! the standard `OTEL_EXPORTER_OTLP_HEADERS`. Each run is one `ronin.run` trace with child spans
//! for model calls (model, tokens, cost), commands, git host calls and drafts. Prompts, diffs
//! and message bodies are never span attributes; log events inside spans are already redacted.

use tracing::Subscriber;
use tracing_subscriber::Layer;
use tracing_subscriber::registry::LookupSpan;

/// What gets exported, unless `RONIN_OTEL_FILTER` says otherwise. Ronin's own spans at info;
/// HTTP internals stay out (the exporter's own requests would otherwise trace themselves).
#[cfg(feature = "otel")]
pub const DEFAULT_FILTER: &str =
    "warn,ronin=info,ronin_cli=info,ronin_core=info,ronin_scheduler=info,ronin_modes=info,ronin_api=info";

/// The traces URL: an explicit endpoint as given (`/v1/traces` added when it has no path), else
/// the standard OTEL variables.
pub fn endpoint(explicit: Option<&str>, env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let with_path = |base: &str| {
        let base = base.trim().trim_end_matches('/');
        if base.ends_with("/v1/traces") {
            base.to_string()
        } else {
            format!("{base}/v1/traces")
        }
    };
    if let Some(url) = explicit.map(str::trim).filter(|u| !u.is_empty()) {
        return Some(with_path(url));
    }
    if let Some(url) = env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").filter(|u| !u.trim().is_empty()) {
        return Some(url.trim().to_string());
    }
    env("OTEL_EXPORTER_OTLP_ENDPOINT")
        .filter(|u| !u.trim().is_empty())
        .map(|u| with_path(&u))
}

/// Flushes and stops the exporter when dropped: keep it alive until the process ends.
pub struct Guard {
    #[cfg(feature = "otel")]
    provider: opentelemetry_sdk::trace::SdkTracerProvider,
}

impl Drop for Guard {
    fn drop(&mut self) {
        #[cfg(feature = "otel")]
        if let Err(e) = self.provider.shutdown() {
            eprintln!("warning: OpenTelemetry export did not flush: {e}");
        }
    }
}

pub type BoxedLayer<S> = Box<dyn Layer<S> + Send + Sync + 'static>;

/// The export layer and its guard, or `None` when no endpoint is configured.
#[cfg(feature = "otel")]
pub fn layer<S>(endpoint: Option<String>) -> Result<Option<(BoxedLayer<S>, Guard)>, String>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_otlp::{SpanExporter, WithExportConfig};
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use tracing_subscriber::EnvFilter;

    let Some(endpoint) = endpoint else { return Ok(None) };
    if !(endpoint.starts_with("http://") || endpoint.starts_with("https://")) {
        return Err(format!("OTLP endpoint must be http(s): `{endpoint}`"));
    }
    let exporter = SpanExporter::builder()
        .with_http()
        .with_endpoint(endpoint)
        .build()
        .map_err(|e| format!("OTLP exporter: {e}"))?;
    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(
            Resource::builder()
                .with_service_name("ronin")
                .with_attribute(opentelemetry::KeyValue::new(
                    "service.version",
                    env!("CARGO_PKG_VERSION"),
                ))
                .build(),
        )
        .build();
    let tracer = provider.tracer("ronin");
    let filter = std::env::var("RONIN_OTEL_FILTER")
        .ok()
        .and_then(|f| EnvFilter::try_new(f).ok())
        .unwrap_or_else(|| EnvFilter::new(DEFAULT_FILTER));
    let layer = tracing_opentelemetry::layer().with_tracer(tracer).with_filter(filter);
    Ok(Some((Box::new(layer), Guard { provider })))
}

/// Built without the `otel` feature: say so instead of silently exporting nothing.
#[cfg(not(feature = "otel"))]
pub fn layer<S>(endpoint: Option<String>) -> Result<Option<(BoxedLayer<S>, Guard)>, String>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    match endpoint {
        Some(_) => Err("this ronin was built without the `otel` feature; rebuild with it to export traces".into()),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_resolve_in_order() {
        let none = |_: &str| None;
        assert_eq!(endpoint(None, none), None);
        assert_eq!(
            endpoint(Some("http://collector:4318"), none).as_deref(),
            Some("http://collector:4318/v1/traces")
        );
        assert_eq!(
            endpoint(Some("https://otlp.example/v1/traces/"), none).as_deref(),
            Some("https://otlp.example/v1/traces")
        );
        let env = |k: &str| (k == "OTEL_EXPORTER_OTLP_ENDPOINT").then(|| "http://localhost:4318/".to_string());
        assert_eq!(endpoint(None, env).as_deref(), Some("http://localhost:4318/v1/traces"));
        let traces = |k: &str| match k {
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT" => Some("http://t:1/custom".to_string()),
            _ => Some("http://ignored:2".to_string()),
        };
        assert_eq!(
            endpoint(None, traces).as_deref(),
            Some("http://t:1/custom"),
            "as given, no path added"
        );
        assert_eq!(
            endpoint(Some("http://flag:3"), traces).as_deref(),
            Some("http://flag:3/v1/traces")
        );
    }

    /// A run span reaches a real HTTP receiver as OTLP protobuf when the guard flushes.
    #[cfg(feature = "otel")]
    #[test]
    fn spans_are_exported_over_otlp_http() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use tracing_subscriber::layer::SubscriberExt;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let receiver = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 8192];
            // Headers, then as much body as Content-Length says.
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if data.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            data
        });

        let (layer, guard) = layer::<tracing_subscriber::Registry>(Some(format!("http://{addr}/v1/traces")))
            .unwrap()
            .expect("an exporter");
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            let span =
                tracing::info_span!(target: "ronin_scheduler", "ronin.run", run_id = "run_test", mode = "triage");
            span.in_scope(|| tracing::info!(target: "ronin_scheduler", "started"));
        });
        drop(guard);

        let request = receiver.join().unwrap();
        let text = String::from_utf8_lossy(&request);
        assert!(text.starts_with("POST /v1/traces"), "{text}");
        assert!(
            text.to_ascii_lowercase()
                .contains("content-type: application/x-protobuf"),
            "{text}"
        );
        assert!(
            text.contains("ronin.run") && text.contains("run_test"),
            "the span and its attributes are exported"
        );
    }
}
