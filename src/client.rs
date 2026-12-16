use serde_json::{json, Value};
use std::error::Error;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const DEFAULT_BATCH_SIZE: u32 = 1000;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
// A full directory scan can legitimately take hours. Keep ordinary RPCs short,
// but do not mistake a long-running index operation for a dead service.
const INDEX_TIMEOUT: Duration = Duration::from_secs(12 * 60 * 60);

/// A small client for the local/NAS/remote JSON-line service protocol.
#[derive(Debug, Clone)]
pub struct ServiceClient {
    address: String,
    timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct CompleteSearch {
    /// Every matching result, accumulated from all transport batches.
    pub results: Vec<Value>,
    /// Total number of matches reported by the service.
    pub total: u64,
}

impl ServiceClient {
    pub fn new(address: impl Into<String>) -> Self {
        Self { address: address.into(), timeout: DEFAULT_TIMEOUT }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn status(&self) -> Result<Value, Box<dyn Error>> {
        self.request(json!({"command": "status"}))
    }

    pub fn set_stop_on_logout(&self, enabled: bool) -> Result<Value, Box<dyn Error>> {
        self.request(json!({"command": "set_stop_on_logout", "enabled": enabled}))
    }

    pub fn set_indexing_threads(&self, threads: usize) -> Result<Value, Box<dyn Error>> {
        self.request(json!({"command": "set_indexing_threads", "threads": threads}))
    }

    pub fn pause_indexing(&self) -> Result<Value, Box<dyn Error>> {
        self.request(json!({"command": "pause_indexing"}))
    }

    pub fn resume_indexing(&self) -> Result<Value, Box<dyn Error>> {
        self.request(json!({"command": "resume_indexing"}))
    }

    pub fn index(&self, paths: &[String]) -> Result<Value, Box<dyn Error>> {
        self.request_with_io_timeout(
            json!({"command": "index", "paths": paths}),
            INDEX_TIMEOUT,
        )
    }

    pub fn set_root_enabled(&self, path: &str, enabled: bool) -> Result<Value, Box<dyn Error>> {
        self.request(json!({"command": "set_root_enabled", "path": path, "enabled": enabled}))
    }

    pub fn rename_file(&self, path: &str, new_name: &str) -> Result<Value, Box<dyn Error>> {
        self.request(json!({"command": "rename_file", "path": path, "new_name": new_name}))
    }
    
    pub fn trash_files(&self, paths: &[String]) -> Result<Value, Box<dyn Error>> {
        self.request(json!({"command": "trash_files", "paths": paths}))
    }

    /// Fetches every match automatically and reports each completed transport batch.
    /// The batch size is an internal transport detail, never a cap on total matches.
    pub fn search_all(
        &self,
        query: &str,
        sort: &str,
        order: &str,
    ) -> Result<CompleteSearch, Box<dyn Error>> {
        let mut results = Vec::new();
        let total = self.search_with_batches(query, sort, order, |batch, _, _| {
            results.extend(batch);
        })?;
        Ok(CompleteSearch { results, total })
    }

    /// Retrieves all matches while delivering each batch as soon as it arrives.
    /// This lets desktop clients display results progressively without waiting
    /// for the entire result set to be transferred.
    pub fn search_with_batches<F>(
        &self,
        query: &str,
        sort: &str,
        order: &str,
        mut on_batch: F,
    ) -> Result<u64, Box<dyn Error>>
    where
        F: FnMut(Vec<Value>, u64, u64),
    {
        let mut offset = 0_u64;
        let mut expected_total = None;
        let mut expected_revision = None;

        loop {
            let response = self.request(json!({
                "command": "search",
                "query": query,
                "limit": DEFAULT_BATCH_SIZE,
                "offset": offset,
                "sort": sort,
                "order": order
            }))?;

            let total = response.get("total").and_then(Value::as_u64)
                .ok_or("Search response is missing a valid total")?;
            match expected_total {
                Some(expected) if expected != total =>
                    return Err("Search result total changed while fetching batches".into()),
                None => expected_total = Some(total),
                _ => {}
            }

            let revision = response.get("revision").and_then(Value::as_u64)
                .ok_or("Search response is missing a valid database revision")?;
            match expected_revision {
                Some(expected) if expected != revision =>
                    return Err("Search index changed while fetching batches; retry the search for a consistent result set".into()),
                None => expected_revision = Some(revision),
                _ => {}
            }

            let batch = response.get("results").and_then(Value::as_array)
                .ok_or("Search response is missing a results array")?;
            if batch.len() > DEFAULT_BATCH_SIZE as usize {
                return Err("Service returned a batch larger than the requested limit".into());
            }
            if batch.is_empty() && response.get("has_more").and_then(Value::as_bool) == Some(true) {
                return Err("Service reported more results but returned an empty batch".into());
            }

            let received = batch.len() as u64;
            let batch = batch.to_vec();
            offset = offset.checked_add(received)
                .ok_or("Search result offset overflowed")?;
            on_batch(batch, offset, total);

            let has_more = response.get("has_more").and_then(Value::as_bool)
                .ok_or("Search response is missing has_more")?;
            if !has_more {
                if offset != total {
                    return Err(format!(
                        "Incomplete search response: received {offset} of {total} results"
                    ).into());
                }
                return Ok(total);
            }
            if offset >= total {
                return Err("Service reported more results after the reported total".into());
            }
        }
    }

    fn request(&self, request: Value) -> Result<Value, Box<dyn Error>> {
        self.request_with_io_timeout(request, self.timeout)
    }

    fn request_with_io_timeout(
        &self,
        request: Value,
        io_timeout: Duration,
    ) -> Result<Value, Box<dyn Error>> {
        let address = self.address.to_socket_addrs()
            .map_err(|error| std::io::Error::new(
                error.kind(), format!("resolving service address {}: {error}", self.address)
            ))?
            .next()
            .ok_or("Service address did not resolve")?;
        let mut stream = TcpStream::connect_timeout(&address, self.timeout)
            .map_err(|error| std::io::Error::new(
                error.kind(), format!("connecting to service at {}: {error}", address)
            ))?;
        stream.set_read_timeout(Some(io_timeout))
            .map_err(|error| std::io::Error::new(
                error.kind(), format!("setting service read timeout: {error}")
            ))?;
        stream.set_write_timeout(Some(io_timeout))
            .map_err(|error| std::io::Error::new(
                error.kind(), format!("setting service write timeout: {error}")
            ))?;

        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        stream.write_all(&line)
            .map_err(|error| std::io::Error::new(
                error.kind(), format!("sending request to service: {error}")
            ))?;
        stream.flush()
            .map_err(|error| std::io::Error::new(
                error.kind(), format!("flushing request to service: {error}")
            ))?;

        let mut response_line = String::new();
        BufReader::new(stream).read_line(&mut response_line)
            .map_err(|error| std::io::Error::new(
                error.kind(), format!("reading response from service: {error}")
            ))?;
        if response_line.is_empty() || !response_line.ends_with('\n') {
            return Err("Service closed the connection without a complete response".into());
        }
        let envelope: Value = serde_json::from_str(&response_line)?;
        if envelope.get("ok").and_then(Value::as_bool) != Some(true) {
            let message = envelope.get("error").and_then(Value::as_str)
                .unwrap_or("Unknown service error");
            return Err(message.to_owned().into());
        }
        envelope.get("data").cloned().ok_or_else(|| "Service response is missing data".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;



    #[test]
    fn index_requests_use_a_long_io_timeout_without_changing_normal_rpc_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["command"], "index");
            thread::sleep(Duration::from_millis(150));
            serde_json::to_writer(&mut stream, &json!({
                "ok": true,
                "data": {"files_discovered": 0, "errors": 0}
            })).unwrap();
            stream.write_all(b"\\n").unwrap();
        });

        let client = ServiceClient::new(address.to_string())
            .with_timeout(Duration::from_millis(50));
        let result = client.index(&["/tmp/deep-search-timeout-test".to_owned()]);
        server.join().unwrap();
        assert!(result.is_ok(), "index must outlive the ordinary 50ms RPC timeout");
    }

    #[test]
    fn search_all_accumulates_every_batch_without_duplicates() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for expected_offset in [0_u64, 1000, 2000] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["command"], "search");
                assert_eq!(request["limit"], 1000);
                let offset = request["offset"].as_u64().unwrap();
                assert_eq!(offset, expected_offset);
                let count = if offset < 2000 { 1000 } else { 505 };
                let results: Vec<Value> = (offset..offset + count)
                    .map(|index| json!({
                        "name": format!("report-{index:04}.txt"),
                        "size_bytes": index
                    }))
                    .collect();
                let response = json!({
                    "ok": true,
                    "data": {
                        "results": results,
                        "total": 2505,
                        "revision": 7,
                        "limit": 1000,
                        "offset": offset,
                        "has_more": offset + count < 2505
                    }
                });
                serde_json::to_writer(&mut stream, &response).unwrap();
                stream.write_all(b"\n").unwrap();
            }
        });

        let complete = ServiceClient::new(address.to_string())
            .search_all("name:report", "name", "asc").unwrap();
        server.join().unwrap();

        assert_eq!(complete.total, 2505);
        assert_eq!(complete.results.len(), 2505);
        assert_eq!(complete.results.first().unwrap()["name"], "report-0000.txt");
        assert_eq!(complete.results.last().unwrap()["name"], "report-2504.txt");
    }

    #[test]
    fn search_with_batches_reports_incremental_progress() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["command"], "search");
            serde_json::to_writer(&mut stream, &json!({
                "ok": true,
                "data": {
                    "results": [{"name": "docker-smoke.txt"}],
                    "total": 1,
                    "revision": 7,
                    "limit": 1000,
                    "offset": 0,
                    "has_more": false
                }
            })).unwrap();
            stream.write_all(b"\n").unwrap();
        });

        let mut progress = Vec::new();
        let total = ServiceClient::new(address.to_string())
            .search_with_batches("docker", "name", "asc", |batch, received, total| {
                progress.push((batch.len() as u64, received, total));
            }).unwrap();
        server.join().unwrap();

        assert_eq!(total, 1);
        assert_eq!(progress, vec![(1, 1, 1)]);
    }

    #[test]
    fn rejects_dataset_changes_between_batches_even_when_total_is_unchanged() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for (offset, revision) in [(0_u64, 10_u64), (1000, 11)] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["offset"], offset);
                let results: Vec<Value> = (0..1000).map(|index| json!({
                    "name": format!("item-{}-{index}", offset)
                })).collect();
                serde_json::to_writer(&mut stream, &json!({
                    "ok": true,
                    "data": {
                        "results": results,
                        "total": 2000,
                        "revision": revision,
                        "has_more": true
                    }
                })).unwrap();
                stream.write_all(b"\n").unwrap();
            }
        });

        let error = ServiceClient::new(address.to_string())
            .search_all("item", "name", "asc").unwrap_err();
        server.join().unwrap();
        assert!(error.to_string().contains("index changed while fetching batches"));
    }

    #[test]
    fn rejects_inconsistent_or_incomplete_batch_sequences() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
            serde_json::to_writer(&mut stream, &json!({
                "ok": true,
                "data": {
                    "results": [{"name": "one.txt"}],
                    "total": 2,
                    "revision": 7,
                    "has_more": false
                }
            })).unwrap();
            stream.write_all(b"\n").unwrap();
        });

        let error = ServiceClient::new(address.to_string())
            .search_all("name:one", "name", "asc").unwrap_err();
        server.join().unwrap();
        assert!(error.to_string().contains("Incomplete search response"));
    }
}
