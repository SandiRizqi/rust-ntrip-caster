# Task List - rust-ntrip-caster Pending Work

**Date:** 2026-12-09  
**Status:** Pending implementation

## Task 1: S3 Upload Verification

**Priority:** HIGH  
**Files:** `src/s3.rs`, `src/recorder.rs`

### Description
Upload raw RTCM files ke S3 sudah diimplementasi di `src/s3.rs`, tapi belum diverifikasi production. Perlu verify:
- Upload benar-benar berjalan di production
- File local dihapus setelah upload sukses
- Retention policy berfungsi

### Subtasks
- [ ] **1.1** Review S3 upload implementation (`src/s3.rs`)
  - [ ] Verify AWS Signature V4 signing
  - [ ] Verify error handling
  - [ ] Verify credentials management (IMDSv2)
- [ ] **1.2** Verify upload flow
  - [ ] Check upload threshold (`CLOSE_MARGIN_S`)
  - [ ] Check local file deletion after upload
  - [ ] Check retention policy enforcement
- [ ] **1.3** Add/verify tests
  - [ ] Add test untuk mock S3 server
  - [ ] Verify error handling scenarios
- [ ] **1.4** Document
  - [ ] Update README.md dengan S3 configuration
  - [ ] Add troubleshooting section

### Acceptance Criteria
- [ ] S3 upload berjalan di production
- [ ] File local dihapus setelah upload sukses
- [ ] Retention policy berfungsi
- [ ] Error handling proper

---

## Task 2: Test Coverage

**Priority:** MEDIUM  
**Files:** `tests/end_to_end.rs`, semua `src/*.rs`

### Description
E2E test sudah ada di `tests/end_to_end.rs`, tapi perlu verify coverage dan tambah jika perlu.

### Subtasks
- [ ] **2.1** Verify existing e2e test coverage
  - [ ] Check NTRIP 1/2 base connections
  - [ ] Check authentication failures
  - [ ] Check base replacement
  - [ ] Check raw file recording
  - [ ] Check rover sessions
- [ ] **2.2** Add unit tests untuk untested edge cases
  - [ ] Add tests untuk `src/s3.rs`
  - [ ] Add tests untuk `src/sync.rs` (beyond basic parsing)
  - [ ] Add tests untuk error scenarios
- [ ] **2.3** Document testing approach

### Acceptance Criteria
- [ ] Semua modul punya unit test
- [ ] Edge cases covered
- [ ] Test run di CI/CD

---

## Task 3: Django Sync Verification

**Priority:** MEDIUM  
**Files:** `src/sync.rs`

### Description
Endpoint `/mobile/ntrip/caster-sync/` belum ter-verify. Perlu verify:
- Contract endpoint Django
- Cache behavior saat Django down
- User sync interval

### Subtasks
- [ ] **3.1** Verify sync endpoint contract
  - [ ] Check request format
  - [ ] Check response format
  - [ ] Check X-Caster-Key header
- [ ] **3.2** Verify cache behavior
  - [ ] Check cache file location (`users-cache.json`)
  - [ ] Verify fallback saat Django down
  - [ ] Verify cache expiration
- [ ] **3.3** Add/verify tests
  - [ ] Add test untuk sync failure
  - [ ] Add test untuk cache restore
- [ ] **3.4** Document
  - [ ] Document Django integration checklist
  - [ ] Document cache behavior

### Acceptance Criteria
- [ ] Endpoint contract verified
- [ ] Cache behavior verified
- [ ] Documented

---

## Task 4: Documentation Update

**Priority:** LOW  
**Files:** `README.md`, `SPEC.md`

### Description
Documentation perlu diupdate dengan informasi terbaru tentang S3 upload dan troubleshooting.

### Subtasks
- [ ] **4.1** Update README.md
  - [ ] Add S3 configuration section
  - [ ] Add troubleshooting section
  - [ ] Add deployment checklist
- [ ] **4.2** Update SPEC.md
  - [ ] Add S3 architecture details
  - [ ] Add sync behavior details
- [ ] **4.3** Add troubleshooting guide
  - [ ] S3 upload fails
  - [ ] Django sync fails
  - [ ] Base disconnects frequently
  - [ ] Raw file not recording

### Acceptance Criteria
- [ ] README.md updated
- [ ] Troubleshooting guide added
- [ ] Deployment checklist added

---

## Priority Summary

1. **Task 1 (S3 Upload)** - Blocker untuk production deployment
2. **Task 3 (Django Sync)** - Blocker untuk rover authentication
3. **Task 2 (Tests)** - Quality assurance
4. **Task 4 (Docs)** - Deployment support

---

## Notes

- All tasks should be verified before production deployment
- Test coverage should be improved iteratively
- Documentation should be updated as tasks progress
