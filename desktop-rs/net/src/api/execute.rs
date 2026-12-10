use std::time::Duration;

use clarp_core::endpoint::error_message;
use reqwest::header::{CONTENT_TYPE, ETAG, HeaderValue, IF_NONE_MATCH};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use url::Url;

use super::{
    ApiClient, ApiReply, Body, JSON_ACCEPT, auth_headers_with_value, http_status_text,
    queue_chip_error, request_error,
};

impl ApiClient {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_get_json(
        &self,
        tag: &str,
        url: Url,
        auth: Option<HeaderValue>,
        cache_key: &str,
        mut cached_etag: Option<HeaderValue>,
        route: Option<&'static str>,
        timeout: Option<Duration>,
        tag_only: bool,
    ) -> ApiReply {
        let mut retried_miss = false;
        loop {
            let mut headers = auth_headers_with_value(auth.as_ref(), JSON_ACCEPT);
            if let Some(etag) = cached_etag.take() {
                headers.insert(IF_NONE_MATCH, etag);
            }
            let mut request = self.api.get(url.clone()).headers(headers);
            if let Some(timeout) = timeout {
                request = request.timeout(timeout);
            }
            let response = match request.send().await {
                Err(error) => {
                    return ApiReply::Failed {
                        tag: tag.to_owned(),
                        message: request_error(&error, timeout),
                        status: 0,
                    };
                }
                Ok(response) => response,
            };
            let status = response.status();
            let etag = response.headers().get(ETAG).cloned();
            if status == StatusCode::NOT_MODIFIED {
                self.record_traffic(route, 0);
                if tag_only {
                    let _ = self.conditional_etags.lock().expect("etag lock").hit(cache_key, etag);
                    return ApiReply::NotModified { tag: tag.to_owned() };
                }
                if let Some(object) = self.json_etag.lock().expect("etag lock").hit(cache_key, etag) {
                    return ApiReply::Json { tag: tag.to_owned(), object };
                }
                if !retried_miss {
                    retried_miss = true;
                    continue;
                }
                return ApiReply::Failed {
                    tag: tag.to_owned(),
                    message: http_status_text(status),
                    status: status.as_u16(),
                };
            }
            let body = response.bytes().await;
            self.record_traffic(route, body.as_ref().map_or(0, |b| b.len() as u64));
            return match body {
                Err(error) => ApiReply::Failed {
                    tag: tag.to_owned(),
                    message: request_error(&error, timeout),
                    status: status.as_u16(),
                },
                Ok(body) if !status.is_success() => ApiReply::Failed {
                    message: if tag.starts_with("queue-chip:") {
                        queue_chip_error(&body, &http_status_text(status))
                    } else {
                        error_message(&body, &http_status_text(status))
                    },
                    tag: tag.to_owned(),
                    status: status.as_u16(),
                },
                Ok(body) => match serde_json::from_slice::<Value>(&body) {
                    Ok(Value::Object(object)) => {
                        if let Some(etag) = etag {
                            if tag_only {
                                let size = etag.as_bytes().len();
                                self.conditional_etags.lock().expect("etag lock").insert(
                                    cache_key.to_owned(),
                                    etag,
                                    (),
                                    size,
                                );
                            } else {
                                self.json_etag.lock().expect("etag lock").insert(
                                    cache_key.to_owned(),
                                    etag,
                                    object.clone(),
                                    body.len(),
                                );
                            }
                        }
                        ApiReply::Json { tag: tag.to_owned(), object }
                    }
                    Ok(_) => ApiReply::Failed {
                        tag: tag.to_owned(),
                        message: "Invalid JSON response: not an object".into(),
                        status: status.as_u16(),
                    },
                    Err(error) => ApiReply::Failed {
                        tag: tag.to_owned(),
                        message: format!("Invalid JSON response: {error}"),
                        status: status.as_u16(),
                    },
                },
            };
        }
    }

    pub(super) async fn execute_mutate_json(
        &self,
        tag: &str,
        method: Method,
        url: Url,
        auth: Option<HeaderValue>,
        body: Body,
        timeout: Option<Duration>,
    ) -> ApiReply {
        let mut request = self.api.request(method, url).headers(auth_headers_with_value(auth.as_ref(), JSON_ACCEPT));
        request = match body {
            Body::None => request,
            Body::Json(value) => request
                .header(CONTENT_TYPE, JSON_ACCEPT)
                .body(serde_json::to_vec(&value).unwrap_or_default()),
            Body::Bytes { body, content_type, headers } => {
                let mut request = request.header(CONTENT_TYPE, content_type).body(body);
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                request
            }
        };
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        match request.send().await {
            Err(error) => ApiReply::Failed {
                tag: tag.to_owned(),
                message: request_error(&error, timeout),
                status: 0,
            },
            Ok(response) => {
                let status = response.status();
                match response.bytes().await {
                    Err(error) => ApiReply::Failed {
                        tag: tag.to_owned(),
                        message: request_error(&error, timeout),
                        status: status.as_u16(),
                    },
                    Ok(body) if !status.is_success() => ApiReply::Failed {
                        message: if tag.starts_with("queue-chip:") {
                            queue_chip_error(&body, &http_status_text(status))
                        } else {
                            error_message(&body, &http_status_text(status))
                        },
                        tag: tag.to_owned(),
                        status: status.as_u16(),
                    },
                    Ok(body) => match serde_json::from_slice::<Value>(&body) {
                        Ok(Value::Object(object)) => ApiReply::Json { tag: tag.to_owned(), object },
                        Ok(_) => ApiReply::Failed {
                            tag: tag.to_owned(),
                            message: "Invalid JSON response: not an object".into(),
                            status: status.as_u16(),
                        },
                        Err(error) => ApiReply::Failed {
                            tag: tag.to_owned(),
                            message: format!("Invalid JSON response: {error}"),
                            status: status.as_u16(),
                        },
                    },
                }
            }
        }
    }
}
