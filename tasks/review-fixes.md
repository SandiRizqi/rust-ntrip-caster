# Review Fixes - Task List

**Date:** 2026-12-09  
**Source:** Code review findings

## Fixes Required

### Fix 1: SSRF Protection for Django Sync URL (HIGH PRIORITY)
**File:** `src/sync.rs`, `src/config.rs`

**Problem:** The `fetch` function at `src/sync.rs:55` makes HTTP requests to `django.sync_url` without URL validation.

**Mitigation:**
1. Add URL validation function in `src/geo.rs` or new `src/netutil.rs`
2. Check:
   - Scheme must be `http` or `https`
   - Host must not be a private IP (127.0.0.0/8, 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16)
   - No redirects allowed
3. Test with valid and invalid URLs

### Fix 2: SSRF Protection for S3 Endpoint (HIGH PRIORITY)
**File:** `src/s3.rs`, `src/config.rs`

**Problem:** The S3 client connects to endpoints without validating the URL scheme or checking for private IPs.

**Mitigation:**
1. Add URL validation in config validation (`src/config.rs`)
2. Check:
   - Scheme must be `http` or `https`
   - Host must not be a private IP
   - No IMDS endpoint (169.254.169.254)
3. Test with valid and invalid endpoints

### Fix 3: Continue Upload on Error (MEDIUM PRIORITY)
**File:** `src/s3.rs`

**Problem:** When upload fails, the loop breaks and doesn't process remaining pending files.

**Mitigation:**
1. Change `break` to `continue` in the error handler
2. Log the error but continue processing other files
3. Update status for each failed/successful upload

### Fix 4: Test Module Organization (LOW PRIORITY - Nit)
**File:** `src/s3.rs`

**Problem:** `mock_server_tests` module is placed after the closing brace of the main tests module.

**Mitigation:**
1. Move `mock_server_tests` inside the main `tests` module
2. Or use `#[cfg(test)]` at file level for separate module

### Fix 5: Streaming Upload (LOW PRIORITY - Nit)
**File:** `src/s3.rs`

**Problem:** Files are read into memory before upload.

**Mitigation:**
1. Use `tokio::fs::File` with streaming
2. Use `tokio_util::io::ReaderStream` for async streaming

### Fix 6: Duplicate Usernames Warning (LOW PRIORITY - Nit)
**File:** `src/sync.rs`

**Problem:** Last-wins behavior for duplicate usernames is not documented.

**Mitigation:**
1. Add warning log when duplicates detected
2. Document behavior in config or code comment

---

## Test Strategy

For each fix:
1. Write failing test (RED)
2. Implement fix (GREEN)
3. Run full test suite
4. Commit with descriptive message
