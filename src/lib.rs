//! A synchronous `http` store for the [`zarrs`](https://docs.rs/zarrs/latest/zarrs/index.html) crate.
//!
//! ```rust
//! # use std::sync::Arc;
//! use zarrs_storage::ReadableStorage;
//! use zarrs_http::HTTPStore;
//!
//! let http_store: ReadableStorage = Arc::new(HTTPStore::new("http://...")?);
//! # Ok::<_, Box<dyn std::error::Error>>(())
//! ```
//!
//! ## Licence
//! `zarrs_http` is licensed under either of
//! - the Apache License, Version 2.0 [LICENSE-APACHE](https://docs.rs/crate/zarrs_http/latest/source/LICENCE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0> or
//! - the MIT license [LICENSE-MIT](https://docs.rs/crate/zarrs_http/latest/source/LICENCE-MIT) or <http://opensource.org/licenses/MIT>, at your option.

use zarrs_storage::{
    byte_range::{ByteRange, ByteRangeIterator, InvalidByteRangeError},
    Bytes, MaybeBytes, MaybeBytesIterator, ReadableStorageTraits, StorageError, StoreKey,
};

use reqwest::{
    header::{CONTENT_LENGTH, RANGE},
    StatusCode, Url,
};
use std::str::FromStr;
use thiserror::Error;

/// A synchronous HTTP store.
#[derive(Debug)]
pub struct HTTPStore {
    base_url: Url,
    batch_range_requests: bool,
    client: reqwest::blocking::Client,
}

#[allow(clippy::needless_pass_by_value)]
fn handle_reqwest_error(err: reqwest::Error) -> StorageError {
    StorageError::Other(err.to_string())
}

fn handle_url_error(err: url::ParseError) -> StorageError {
    StorageError::Other(err.to_string())
}

impl HTTPStore {
    /// Create a new HTTP store at a given `base_url`.
    ///
    /// # Errors
    ///
    /// Returns a [`HTTPStoreCreateError`] if `base_url` is not a valid URL.
    pub fn new(base_url: &str) -> Result<Self, HTTPStoreCreateError> {
        let base_url = Url::from_str(base_url)
            .map_err(|_| HTTPStoreCreateError::InvalidBaseURL(base_url.into()))?;
        let client = reqwest::blocking::Client::new();
        Ok(Self {
            base_url,
            batch_range_requests: true,
            client,
        })
    }

    /// Set whether to batch range requests.
    ///
    /// By default, nearby ranges are read together in a single contiguous request,
    /// fetching at most 64 KiB of gaps per request. Disable batching to request
    /// each non-empty range separately.
    pub fn set_batch_range_requests(&mut self, batch_range_requests: bool) {
        self.batch_range_requests = batch_range_requests;
    }

    /// Maps a [`StoreKey`] to a HTTP [`Url`].
    ///
    /// # Errors
    ///
    /// Returns an error if the URL is invalid.
    pub fn key_to_url(&self, key: &StoreKey) -> Result<Url, url::ParseError> {
        let mut url = self.base_url.as_str().to_string();
        if !key.as_str().is_empty() {
            url +=
                ("/".to_string() + key.as_str().strip_prefix('/').unwrap_or(key.as_str())).as_str();
        }
        Url::parse(&url)
    }
}

impl ReadableStorageTraits for HTTPStore {
    fn get(&self, key: &StoreKey) -> Result<MaybeBytes, StorageError> {
        let url = self.key_to_url(key).map_err(handle_url_error)?;
        let response = self.client.get(url).send().map_err(handle_reqwest_error)?;
        match response.status() {
            StatusCode::OK => Ok(Some(response.bytes().map_err(handle_reqwest_error)?)),
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(StorageError::from(format!(
                "http unexpected status code: {}",
                response.status()
            ))),
        }
    }

    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        byte_ranges: ByteRangeIterator<'a>,
    ) -> Result<MaybeBytesIterator<'a>, StorageError> {
        let url = self.key_to_url(key).map_err(handle_url_error)?;
        let Some(size) = self.size_key(key)? else {
            return Ok(None);
        };
        let capacity = byte_ranges.size_hint().0;
        let mut values = Vec::with_capacity(capacity);
        let mut ranges = Vec::with_capacity(capacity);
        for (index, range) in byte_ranges.enumerate() {
            let valid = match range {
                ByteRange::FromStart(start, length) => {
                    start <= size && length.unwrap_or(0) <= size - start
                }
                ByteRange::Suffix(length) => length <= size,
            };
            if !valid {
                return Err(InvalidByteRangeError::new(range, size).into());
            }
            values.push(Bytes::new());
            let range = range.to_range(size);
            if !range.is_empty() {
                ranges.push((index, range));
            }
        }

        // Sort for coalescing, then put the slices back in the caller's order.
        if self.batch_range_requests {
            ranges.sort_unstable_by_key(|(_, range)| range.start);
        }
        let mut remaining = ranges.as_slice();
        while let Some((_, first)) = remaining.first() {
            let mut request = first.clone();
            let mut count = 1;
            if self.batch_range_requests {
                // Bound the extra bytes fetched across all gaps in this request.
                let mut budget = 64 * 1024_u64;
                for (_, range) in &remaining[1..] {
                    let gap = range.start.saturating_sub(request.end);
                    if gap > budget {
                        break;
                    }
                    budget -= gap;
                    request.end = request.end.max(range.end);
                    count += 1;
                }
            }

            let range = format!("bytes={}-{}", request.start, request.end - 1);
            let response = self
                .client
                .get(url.clone())
                .header(RANGE, range)
                .send()
                .map_err(handle_reqwest_error)?;
            match response.status() {
                StatusCode::PARTIAL_CONTENT => {}
                StatusCode::OK => {
                    // The server ignored Range. Reuse the full body for all remaining ranges.
                    request = 0..size;
                    count = remaining.len();
                }
                status => {
                    return Err(StorageError::from(format!(
                        "the http server responded with status {status} for the byte range request"
                    )))
                }
            }
            let bytes = response.bytes().map_err(handle_reqwest_error)?;
            let expected = request.end - request.start;
            if bytes.len() as u64 != expected {
                return Err(StorageError::from(format!(
                    "expected {expected} bytes for the http range request, got {}",
                    bytes.len()
                )));
            }
            for (index, range) in &remaining[..count] {
                // Each offset is within the response body, so it fits in usize.
                let start = usize::try_from(range.start - request.start).unwrap();
                let end = usize::try_from(range.end - request.start).unwrap();
                values[*index] = bytes.slice(start..end);
            }
            remaining = &remaining[count..];
        }
        Ok(Some(Box::new(values.into_iter().map(Ok))))
    }

    fn size_key(&self, key: &StoreKey) -> Result<Option<u64>, StorageError> {
        let url = self.key_to_url(key).map_err(handle_url_error)?;
        let response = self.client.head(url).send().map_err(handle_reqwest_error)?;
        match response.status() {
            StatusCode::OK => {
                let length = response
                    .headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|header_value| header_value.to_str().ok())
                    .and_then(|header_str| u64::from_str(header_str).ok())
                    .ok_or_else(|| StorageError::from("content length response is invalid"))?;
                Ok(Some(length))
            }
            StatusCode::NOT_FOUND => Ok(None),
            _ => Err(StorageError::from(format!(
                "http size_key has status code {}",
                response.status()
            ))),
        }
    }

    fn supports_get_partial(&self) -> bool {
        true // NOTE: Not all HTTP servers support range requests, but optimistically assume so here.
             // FIXME: Do a capability check on init?
    }
}

/// A HTTP store creation error.
#[derive(Debug, Error)]
pub enum HTTPStoreCreateError {
    /// An IO error.
    #[error(transparent)]
    IOError(#[from] std::io::Error),
    /// The URL is not valid.
    #[error("base URL {0} is not valid")]
    InvalidBaseURL(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    const HTTP_TEST_PATH_REF: &str =
        "https://raw.githubusercontent.com/zarrs/zarrs/main/zarrs/tests/data/store";

    #[test]
    #[cfg_attr(miri, ignore)]
    fn http_store() -> Result<(), Box<dyn Error>> {
        let mut store = HTTPStore::new(HTTP_TEST_PATH_REF).unwrap();
        zarrs_storage::store_test::store_read(&store)?;
        store.set_batch_range_requests(false);
        zarrs_storage::store_test::store_read(&store)?;
        Ok(())
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn http_store_bad_url() {
        assert!(HTTPStore::new("invalid").is_err());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn http_store_bad_request() -> Result<(), Box<dyn Error>> {
        let mut server = mockito::Server::new();
        let get = server
            .mock("GET", "/data/zarr.json")
            .with_status(400)
            .create();
        let head = server
            .mock("HEAD", "/data/zarr.json")
            .with_status(400)
            .expect(2)
            .create();
        let store = HTTPStore::new(&format!("{}/data", server.url()))?;
        assert!(store.get(&"zarr.json".try_into().unwrap()).is_err());
        assert!(store
            .get_partial(
                &"zarr.json".try_into().unwrap(),
                ByteRange::FromStart(0, None)
            )
            .is_err());
        assert!(store.size_key(&"zarr.json".try_into().unwrap()).is_err());
        get.assert();
        head.assert();
        Ok(())
    }

    fn mock_chunk(size: usize) -> (mockito::ServerGuard, HTTPStore) {
        let mut server = mockito::Server::new();
        server
            .mock("HEAD", "/data/chunk")
            .with_header("content-length", &size.to_string())
            .create();
        let store = HTTPStore::new(&format!("{}/data", server.url())).unwrap();
        (server, store)
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn strided_ranges() -> Result<(), Box<dyn Error>> {
        // Four bytes from each row of a transposed 32 x 32 x 32 chunk.
        let chunk: Vec<u8> = (0..=250).cycle().take(32 * 1024).collect();
        let (mut server, store) = mock_chunk(chunk.len());
        let get = server
            .mock("GET", "/data/chunk")
            .match_header("range", "bytes=0-32739")
            .with_status(206)
            .with_header("content-range", "bytes 0-32739/32768")
            .with_body(&chunk[..32740])
            .create();
        let ranges = (0..1024).map(|i| ByteRange::FromStart(i * 32, Some(4)));
        let parts = store
            .get_partial_many(&"chunk".try_into()?, Box::new(ranges))?
            .unwrap()
            .collect::<Result<Vec<_>, _>>()?;
        get.assert();
        assert_eq!(parts.len(), 1024);
        for (part, row) in parts.iter().zip(chunk.chunks_exact(32)) {
            assert_eq!(part.as_ref(), &row[..4]);
        }
        Ok(())
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn separate_ranges() -> Result<(), Box<dyn Error>> {
        // A large gap splits a batch. With batching disabled even a small gap does.
        for (batch, size) in [(true, 100_000), (false, 8)] {
            let (mut server, mut store) = mock_chunk(size);
            store.set_batch_range_requests(batch);
            let suffix = server
                .mock("GET", "/data/chunk")
                .match_header("range", format!("bytes={}-{}", size - 2, size - 1).as_str())
                .with_status(206)
                .with_body("gh")
                .create();
            let first = server
                .mock("GET", "/data/chunk")
                .match_header("range", "bytes=0-0")
                .with_status(206)
                .with_body("a")
                .create();
            let ranges = [
                ByteRange::Suffix(2),
                ByteRange::from(0..0),
                ByteRange::from(0..1),
            ];
            let parts = store
                .get_partial_many(&"chunk".try_into()?, Box::new(ranges.into_iter()))?
                .unwrap()
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(parts, ["gh", "", "a"]);
            suffix.assert();
            first.assert();
        }
        Ok(())
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn server_ignores_range() -> Result<(), Box<dyn Error>> {
        let (mut server, mut store) = mock_chunk(8);
        let get = server
            .mock("GET", "/data/chunk")
            .with_body("abcdefgh")
            .create();
        store.set_batch_range_requests(false);
        let ranges = [
            ByteRange::from(5..),
            ByteRange::from(1..3),
            ByteRange::from(5..),
        ];
        let parts = store
            .get_partial_many(&"chunk".try_into()?, Box::new(ranges.into_iter()))?
            .unwrap()
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(parts, ["fgh", "bc", "fgh"]);
        get.assert();
        Ok(())
    }
}
