//! Serves the files embedded in the binary: the GUI.

use axum::{
    body::Body,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use rust_embed::{EmbeddedFile, RustEmbed};

const INDEX_FILE: &str = "index.html";

/// What a request for `path` gets from the files in `E`.
enum Found {
    File(EmbeddedFile),
    /// A directory asked for without its trailing slash: the page's relative
    /// links only resolve from the address with the slash.
    Directory(String),
    Nothing,
}

fn find<E: RustEmbed>(path: &str) -> Found {
    let path = path.trim_start_matches('/');
    if path.is_empty() || path.ends_with('/') {
        return match E::get(&format!("{path}{INDEX_FILE}")) {
            Some(file) => Found::File(file),
            None => Found::Nothing,
        };
    }
    if E::get(&format!("{path}/{INDEX_FILE}")).is_some() {
        return Found::Directory(format!("/{path}/"));
    }
    match E::get(path) {
        Some(file) => Found::File(file),
        None => Found::Nothing,
    }
}

/// The entity tag of a file: its hash, so it changes exactly when the file
/// does.
fn entity_tag(file: &EmbeddedFile) -> String {
    let hash: String = file
        .metadata
        .sha256_hash()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("\"{hash}\"")
}

/// Whether the browser says it holds the file as it is now: one of the
/// entity tags it names is the file's, or it names `*` for any copy at all.
fn has_current_copy(headers: &HeaderMap, entity_tag: &str) -> bool {
    const ANY_COPY: &str = "*";
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            // `*` stands alone; inside a quoted tag it is just a character.
            // A tag of ours holds no comma, so no piece of another tag that
            // does can be taken for it.
            value.trim() == ANY_COPY
                || value
                    .split(',')
                    .any(|tag| tag.trim().trim_start_matches("W/") == entity_tag)
        })
}

/// Serve the file embedded in `E` that the request names.
///
/// Every answer says `Cache-Control: no-cache`, so a browser asks again on
/// each load and is told by the entity tag whether its copy still holds.
/// Without it the browser's own guess keeps an old `viewer.js` across a
/// mayara update, until the user forces a reload.
pub(super) async fn serve<E: RustEmbed>(method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let no_cache = [(header::CACHE_CONTROL, "no-cache")];
    if method != Method::GET && method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            no_cache,
            [(header::ALLOW, "GET, HEAD")],
            "Method not allowed",
        )
            .into_response();
    }
    match find::<E>(uri.path()) {
        Found::Nothing => (StatusCode::NOT_FOUND, no_cache, "Not found").into_response(),
        Found::Directory(location) => (
            StatusCode::MOVED_PERMANENTLY,
            no_cache,
            [(header::LOCATION, location)],
        )
            .into_response(),
        Found::File(file) => {
            let entity_tag = entity_tag(&file);
            if has_current_copy(&headers, &entity_tag) {
                return (
                    StatusCode::NOT_MODIFIED,
                    no_cache,
                    [(header::ETAG, entity_tag)],
                )
                    .into_response();
            }
            (
                no_cache,
                [
                    (header::ETAG, entity_tag),
                    (header::CONTENT_TYPE, file.metadata.mimetype().to_string()),
                ],
                Body::from(file.data),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::Assets;
    use axum::body::to_bytes;

    async fn get(path: &str, headers: HeaderMap) -> Response {
        serve::<Assets>(Method::GET, path.parse().unwrap(), headers).await
    }

    #[tokio::test]
    async fn a_file_is_served_with_its_type_and_entity_tag() {
        let response = get("/gui/api.js", HeaderMap::new()).await;

        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers().clone();
        assert!(
            headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .contains("javascript")
        );
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert!(headers.contains_key(header::ETAG));
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body, Assets::get("gui/api.js").unwrap().data.as_ref());
    }

    #[tokio::test]
    async fn a_directory_serves_its_index_page() {
        for path in ["/", "/gui/"] {
            let response = get(path, HeaderMap::new()).await;

            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(response.headers()[header::CONTENT_TYPE], "text/html");
        }
    }

    #[tokio::test]
    async fn a_directory_without_its_slash_is_sent_to_the_one_with() {
        let response = get("/gui", HeaderMap::new()).await;

        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(response.headers()[header::LOCATION], "/gui/");
    }

    #[tokio::test]
    async fn a_browser_with_the_current_copy_is_not_sent_it_again() {
        let first = get("/gui/api.js", HeaderMap::new()).await;
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, first.headers()[header::ETAG].clone());

        let response = get("/gui/api.js", headers).await;

        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn a_browser_with_an_old_copy_is_sent_the_file() {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, "\"old\"".parse().unwrap());

        let response = get("/gui/api.js", headers).await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    /// A browser may name the copies it holds in several header lines, or
    /// say `*` for whichever copy it has.
    #[tokio::test]
    async fn a_current_copy_is_found_in_any_header_line_and_as_a_wildcard() {
        let current = get("/gui/api.js", HeaderMap::new()).await.headers()[header::ETAG].clone();
        let mut in_second_line = HeaderMap::new();
        in_second_line.append(header::IF_NONE_MATCH, "\"old\"".parse().unwrap());
        in_second_line.append(header::IF_NONE_MATCH, current);
        let mut wildcard = HeaderMap::new();
        wildcard.insert(header::IF_NONE_MATCH, "*".parse().unwrap());

        for headers in [in_second_line, wildcard] {
            let response = get("/gui/api.js", headers).await;

            assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        }
    }

    #[tokio::test]
    async fn a_star_inside_another_entity_tag_is_no_wildcard() {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, "\"a,*,b\"".parse().unwrap());

        let response = get("/gui/api.js", headers).await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_file_that_does_not_exist_is_not_found() {
        let response = get("/gui/absent.js", HeaderMap::new()).await;

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn only_reading_is_allowed() {
        let response = serve::<Assets>(
            Method::POST,
            "/gui/api.js".parse().unwrap(),
            HeaderMap::new(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()[header::ALLOW], "GET, HEAD");
    }
}
