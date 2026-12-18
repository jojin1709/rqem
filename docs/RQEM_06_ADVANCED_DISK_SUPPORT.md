# RQEM Phase 5 — Advanced Disk Support

This document records the QCOW2 audit, design decisions, implemented features, bug fixes, and test results for **Phase 5 (`phase-5-advanced-disk-support`)**.

---

## 1. Pre-Implementation Storage Audit

### 1.1 Existing Capabilities
- **`RawImage` (`rqem-block/src/raw.rs`):** Read/write/flush with bounds checking (`check_range`) and read-only enforcement.
- **`Qcow2Image` (`rqem-block/src/qcow2.rs`):**
  - Parses QCOW2 v2/v3 headers (`version`, `cluster_bits` 9..=21, `virtual_size`, `l1_size`, `l1_table_offset`, `refcount_table_offset`, `refcount_table_clusters`, `refcount_order` 0/3/4, `incompatible_features` dirty/compression-type).
  - Performs 2-level L1/L2 translation for reads (returning zeros for unallocated and `OFLAG_ZERO` clusters).
  - Performs copy-on-write cluster/L2 allocation on writes, appending clusters at EOF and updating refcounts in existing refcount blocks.
  - Rejects compressed clusters, encrypted images, unknown incompatible features, and backing files.

### 1.2 Limitations Identified
1. **No refcount table growth:** `set_cluster_refcount` fails with `UnsupportedFeature("refcount table full")` once `block_idx >= refcount_table_clusters * (cluster_size / 8)`.
2. **No cluster reuse:** `alloc_cluster` always appends at EOF (`len.div_ceil(cs) * cs`) and never reuses clusters whose refcount dropped to `0`.
3. **No refcount increment/decrement or shared-cluster COW:** Only `set_cluster_refcount(off, 1)` exists; writing to a cluster with `OFLAG_COPIED == 0` or `refcount > 1` would overwrite shared data.
4. **No backing-file support:** `backing_file_offset != 0 || backing_file_size != 0` is rejected on open.

### 1.3 Risks & Confirmed Bugs in Existing Code
1. **Missing self-refcount on newly allocated refcount blocks:** When `set_cluster_refcount` allocates a new refcount block cluster, it records the block in `refcount_table` but never sets the refcount of that refcount block cluster itself to `1`.
2. **Unchecked header & metadata bounds:**
   - `read_header` always reads 128 bytes (fails on minimal 72-byte v2 headers) and does not validate `header_length`, `l1_table_offset`, `refcount_table_offset`, `l1_size`, or `refcount_table_clusters` against alignment or file bounds.
   - `l1_table_offset + l1_index * 8`, `l2_table_off + l2_index * 8`, and `refcount_table_offset + block_idx * 8` use unchecked arithmetic and do not verify cluster alignment or host file bounds.
3. **Partial error-safety:** `alloc_cluster` extends the file before refcounts/tables are updated; failed metadata writes could leave unreferenced clusters or inconsistent state.

### 1.4 Implementation Order
1. **Header & metadata validation hardening:** Safe v2/v3 header parsing, alignment/bounds checks, checked arithmetic, and `InvalidMetadata` / `CorruptImage` error variants.
2. **Refcount block self-refcounts, increment/decrement & refcount table growth:** Fix self-refcount, add `increment_refcount` / `decrement_refcount`, and implement spec-compliant refcount table growth (allocating contiguous table clusters, copying entries, updating header, freeing old table).
3. **Cluster reuse & shared-cluster COW:** Scan/reuse `refcount == 0` clusters inside the file, and copy-on-write when `OFLAG_COPIED == 0` or `refcount > 1`.
4. **Backing-file support:** Read-only backing chain (depth-capped, relative path resolution, `OFLAG_ZERO` precedence, partial-write COW prefill from backing file).
5. **Comprehensive tests & verification:** Unit tests for every feature and malformed/truncated image edge case, plus full workspace `fmt`/`clippy`/`test` and WHPX integration tests.

---

## 2. Implemented Features & Bug Fixes

### 2.1 Header & Metadata Validation (`rqem-block/src/lib.rs`, `rqem-block/src/qcow2.rs`)
- Added `BlockError::InvalidMetadata(String)` for truncated headers, misaligned offsets, out-of-bounds table pointers, arithmetic overflows, and cyclic/oversized backing chains.
- `Qcow2Image::read_and_validate_header` now supports minimal 72-byte v2 headers and validates v3 `header_length` (`>= 104`, `<= cluster_size`, 8-byte aligned), `cluster_bits` (`9..=21`), `refcount_order` (`0` or `3..=6`, rejecting sub-byte `< 3`), `l1_size <= MAX_L1_ENTRIES`, `refcount_table_clusters <= MAX_REFCOUNT_TABLE_CLUSTERS`, and host file boundaries for L1 and refcount tables.
- Added `validate_cluster_offset` checks across L1, L2, refcount block, and data cluster accesses.

### 2.2 Refcount Block Allocation, Increment/Decrement & Refcount Table Growth
- **Fixed missing self-refcount:** When `set_cluster_refcount_direct` allocates a new refcount block cluster, it now sets that refcount block cluster's own refcount to `1`.
- Added `increment_refcount` and `decrement_refcount` with overflow/underflow checks and `next_free_cluster` hint updates.
- Implemented `grow_refcount_table`: allocates contiguous clusters at EOF for the doubled/expanded table, copies existing entries, pre-allocates and initializes any refcount blocks needed to self-refcount the new table and new blocks, atomically updates on-disk header fields (`refcount_table_offset` at `48`, `refcount_table_clusters` at `56`), and frees the old refcount table clusters.

### 2.3 Cluster Reuse & Shared-Cluster Copy-on-Write
- `alloc_cluster` scans from `next_free_cluster` for `refcount == 0` clusters inside the file (zeroing and marking refcount `1`) before extending EOF.
- `ensure_cluster_allocated` performs copy-on-write on both L2 tables and data clusters whenever `OFLAG_COPIED == 0` or `cluster_refcount > 1`, decrementing the old cluster's refcount after updating the L1/L2 entry.

### 2.4 Backing-File Support (`rqem-block/src/lib.rs`, `rqem-block/src/qcow2.rs`)
- Parses `backing_file_offset` and `backing_file_size` (`<= 4096` bytes, UTF-8, within header cluster).
- Resolves relative paths against the overlay image's parent directory and opens the backing image read-only via `open_image_with_depth` with `MAX_BACKING_DEPTH = 16` cycle protection.
- `read_at` falls back to the backing image for unallocated clusters while honoring `OFLAG_ZERO` precedence (never falling through to backing).
- `ensure_cluster_allocated` prefills newly allocated overlay clusters from the backing image before partial writes.

---

## 3. Remaining Limitations

1. **Compressed clusters (`OFLAG_COMPRESSED`):** Explicitly rejected with `BlockError::CompressedCluster`.
2. **Sub-byte refcounts (`refcount_order < 3` when non-zero):** Explicitly rejected with `BlockError::UnsupportedFeature`.
3. **Encrypted QCOW2 images & unknown `incompatible_features`:** Explicitly rejected on open.
4. **Internal snapshots & image resize (`virtual_size` growth):** Not implemented; external backing-file overlays are supported instead.

---

## 4. Verification Results

- `cargo fmt --check`: **passed**
- `cargo clippy --workspace --all-targets -- -D warnings`: **passed** (0 warnings)
- `cargo test --workspace`: **passed** (`63 passed; 0 failed; 4 ignored`), including `10` tests in `rqem-block`:
  - `raw::tests::raw_roundtrip`
  - `qcow2::tests::qcow2_header_and_reads`
  - `qcow2::tests::qcow2_cow_allocates_data_cluster`
  - `qcow2::tests::qcow2_cow_allocates_new_l2_table`
  - `qcow2::tests::qcow2_readonly_rejects_writes`
  - `qcow2::tests::qcow2_refcount_block_alloc_has_self_refcount_and_inc_dec_reuse`
  - `qcow2::tests::qcow2_refcount_table_growth_and_reopen`
  - `qcow2::tests::qcow2_shared_cluster_cow_preserves_other_ref`
  - `qcow2::tests::qcow2_backing_file_reads_zero_override_and_cow`
  - `qcow2::tests::qcow2_rejects_truncated_and_malformed_images`
- `cargo test --release -p rqem-cli --test linux_boot_whpx -- --ignored --test-threads=1`: **passed** (`4 passed; 0 failed`)
