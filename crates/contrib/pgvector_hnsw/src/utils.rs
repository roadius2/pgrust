use crate::layout::*;
use core::cell::Cell;
use bufmgr::{
    LockBuffer, MarkBufferDirty, UnlockReleaseBuffer, BUFFER_LOCK_EXCLUSIVE,
    BUFFER_LOCK_SHARE,
};
use datum::Datum;
use mcx::{Mcx, PgVec};
use pairingheap::PairingHeap;
use types_core::{BlockNumber, Buffer, ForkNumber, InvalidOid, Oid};
use types_error::{PgError, PgResult};
use types_hnsw::*;
use types_rel::Relation;
use types_storage::bufpage::{PageMut, PageRef};
use types_tuple::itemptr::{ItemPointerData, ItemPointerIsValid};

pub fn hnsw_get_m(index: &Relation<'_>) -> i32 {
    index
        .rd_options
        .as_ref()
        .and_then(|o| o.hnsw())
        .map(|o| o.m)
        .unwrap_or(HNSW_DEFAULT_M)
}

pub fn hnsw_get_ef_construction(index: &Relation<'_>) -> i32 {
    index
        .rd_options
        .as_ref()
        .and_then(|o| o.hnsw())
        .map(|o| o.ef_construction)
        .unwrap_or(HNSW_DEFAULT_EF_CONSTRUCTION)
}

const HNSW_NPROCS: usize = 3;

fn index_getprocid(index: &Relation<'_>, procnum: u16) -> Oid {
    index
        .rd_support
        .get(procnum as usize - 1)
        .copied()
        .unwrap_or(0)
}

pub fn init_support(index: &Relation<'_>) -> PgResult<HnswSupport> {
    let _ = HNSW_NPROCS;
    let dist = index_getprocid(index, HNSW_DISTANCE_PROC);
    if dist == 0 {
        return Err(PgError::error(format!(
            "missing support function 1 for index \"{}\"",
            index.name()
        ))
        .into());
    }
    let norm = index_getprocid(index, HNSW_NORM_PROC);
    Ok(HnswSupport {
        procinfo: fmgr_seams::fmgr_info::call(dist)?,
        normprocinfo: if norm != 0 {
            Some(fmgr_seams::fmgr_info::call(norm)?)
        } else {
            None
        },
        collation: index.rd_indcollation.first().copied().unwrap_or(0),
    })
}

// HnswGetTypeInfo's default, no proc 3 (hnswutils.c:1403-1412): the
// vector opclasses.
pub static VECTOR_TYPE_INFO: HnswTypeInfo = HnswTypeInfo {
    max_dimensions: HNSW_MAX_DIM as i32,
    dimensions: pgvector::funcs::fc_vector_dims,
    normalize: Some(pgvector::funcs::fc_l2_normalize),
    check_value: None,
};

// hnsw_halfvec_support (hnswutils.c:1418-1430).
pub static HALFVEC_TYPE_INFO: HnswTypeInfo = HnswTypeInfo {
    max_dimensions: HNSW_MAX_DIM as i32 * 2,
    dimensions: pgvector::halfvec::fc_halfvec_vector_dims,
    normalize: Some(pgvector::halfvec::fc_halfvec_l2_normalize),
    check_value: None,
};

// hnsw_bit_support (hnswutils.c:1432-1444): dimensions is varbit.c's
// bitlength.
pub static BIT_TYPE_INFO: HnswTypeInfo = HnswTypeInfo {
    max_dimensions: HNSW_MAX_DIM as i32 * 32,
    dimensions: adt_varbit::fc_bitlength,
    normalize: None,
    check_value: None,
};

// hnsw_sparsevec_support (hnswutils.c:1446-1458).
pub static SPARSEVEC_TYPE_INFO: HnswTypeInfo = HnswTypeInfo {
    max_dimensions: pgvector::sparsevec::SPARSEVEC_MAX_DIM,
    dimensions: pgvector::sparsevec::fc_sparsevec_vector_dims,
    normalize: Some(pgvector::sparsevec::fc_sparsevec_l2_normalize),
    check_value: Some(sparsevec_check_value),
};

// SparsevecCheckValue (hnswutils.c:1384-1393).
fn sparsevec_check_value(img: &[u8]) -> PgResult<()> {
    let v = pgvector::sparsevec::SparseView::from_payload(&img[4..])?;
    if v.nnz() > HNSW_MAX_NNZ as usize {
        return Err(PgError::error(format!(
            "sparsevec cannot have more than {HNSW_MAX_NNZ} non-zero elements for hnsw index"
        ))
        .with_sqlstate(types_error::ERRCODE_PROGRAM_LIMIT_EXCEEDED)
        .with_location("hnswutils.c", 1392, "SparsevecCheckValue")
        .into());
    }
    Ok(())
}

// The type info a support proc 3 names, by its C symbol. C calls the proc
// and gets a pointer to its static HnswTypeInfo; pgrust maps the symbol to
// the same static table (spec §5.4), so the hnsw_*_support functions are
// never called through fmgr.
pub fn hnsw_type_info_for_symbol(symbol: &str) -> Option<&'static HnswTypeInfo> {
    Some(match symbol {
        "hnsw_halfvec_support" => &HALFVEC_TYPE_INFO,
        "hnsw_bit_support" => &BIT_TYPE_INFO,
        "hnsw_sparsevec_support" => &SPARSEVEC_TYPE_INFO,
        _ => return None,
    })
}

// HnswGetTypeInfo (hnswutils.c:1398-1416). The symbol is a LANGUAGE c proc's
// pg_proc.prosrc (pgvector::support_proc_symbol), what C's fmgr looks up in
// the library.
// DIVERGENCE: C calls any proc 3 and trusts the pointer it returns; pgrust
// knows only pgvector's three support functions and raises otherwise.
pub fn hnsw_get_type_info(index: &Relation<'_>) -> PgResult<&'static HnswTypeInfo> {
    let procid = index_getprocid(index, HNSW_TYPE_INFO_PROC);
    if procid == InvalidOid {
        return Ok(&VECTOR_TYPE_INFO);
    }
    let symbol = pgvector::support_proc_symbol(procid)?.unwrap_or_default();
    hnsw_type_info_for_symbol(&symbol).ok_or_else(|| {
        PgError::error(format!(
            "hnsw type support function \"{symbol}\" of index \"{}\" is not supported",
            index.name()
        ))
        .with_sqlstate(types_error::ERRCODE_FEATURE_NOT_SUPPORTED)
        .into()
    })
}

// HnswCheckDim (hnswutils.c:1365-1374, pgvector 0.8.7).
pub fn hnsw_check_dim(
    expected: i32,
    type_info: &HnswTypeInfo,
    collation: Oid,
    mcx: Mcx<'_>,
    value: Datum,
) -> PgResult<()> {
    let dim = types_fmgr::fcinfo::direct_function_call1_coll_in(type_info.dimensions, collation, mcx, value)?
        .as_i32();
    if dim != expected {
        return Err(PgError::error(format!("expected {expected} dimensions, not {dim}"))
            .with_sqlstate(types_error::ERRCODE_DATA_EXCEPTION)
            .with_location("hnswutils.c", 1373, "HnswCheckDim")
            .into());
    }
    Ok(())
}

// HnswNormValue (hnswutils.c:164-168): the type's normalize function on a
// detoasted image; the result is a fresh image in `mcx`.
// DIVERGENCE: C calls a NULL normalize (bit given a norm proc by a
// hand-written opclass) and crashes; pgrust raises instead.
pub fn hnsw_norm_value<'m>(
    type_info: &HnswTypeInfo,
    collation: Oid,
    mcx: Mcx<'m>,
    img: &[u8],
) -> PgResult<PgVec<'m, u8>> {
    let Some(normalize) = type_info.normalize else {
        return Err(PgError::error("hnsw type info has no normalize function").into());
    };
    let d = types_fmgr::fcinfo::direct_function_call1_coll_in(
        normalize,
        collation,
        mcx,
        Datum::from_usize(img.as_ptr() as usize),
    )?;
    let p = d.as_usize() as *const u8;
    // SAFETY: the normalize functions return a 4-byte-header varlena image
    // allocated in `mcx`.
    let out = unsafe { core::slice::from_raw_parts(p, types_tuple::varatt::varsize_any(p)) };
    let mut v: PgVec<'m, u8> = mcx::vec_with_capacity_in_infallible(mcx, out.len());
    let _ = mcx::vec_append_bytes(&mut v, out);
    Ok(v)
}

#[inline]
pub fn buf_page_mut(buffer: Buffer) -> PageMut<'static> {
    // SAFETY: caller holds the content lock required for its access mode.
    unsafe { PageMut::from_raw(bufmgr_seams::buffer_get_page::call(buffer)) }
}

#[inline]
pub fn buf_page_bytes<'a>(buffer: Buffer) -> &'a [u8] {
    // SAFETY: caller holds at least a share lock.
    unsafe {
        core::slice::from_raw_parts(
            bufmgr_seams::buffer_get_page::call(buffer).as_ptr(),
            types_core::BLCKSZ,
        )
    }
}

#[inline]
pub fn buf_page_bytes_mut<'a>(buffer: Buffer) -> &'a mut [u8] {
    // SAFETY: caller holds the exclusive content lock.
    unsafe {
        core::slice::from_raw_parts_mut(
            bufmgr_seams::buffer_get_page::call(buffer).as_ptr(),
            types_core::BLCKSZ,
        )
    }
}

pub fn item_bytes<'a>(page: &PageRef<'a>, offno: u16) -> &'a [u8] {
    let id = page.item_id(offno);
    let (p, len) = page.item_raw(id);
    // SAFETY: item_raw bounds the item within the page (lock held by caller).
    unsafe { core::slice::from_raw_parts(p, len as usize) }
}

// HnswNewBuffer: ReadBufferExtended(P_NEW) + exclusive lock.
pub fn new_buffer(index: &Relation<'_>, fork_num: ForkNumber) -> PgResult<Buffer> {
    let (buffer, extended_by) = bufmgr_seams::extend_buffered_rel_by::call(
        index,
        fork_num,
        None,
        bufmgr_seams::EB_LOCK_FIRST,
        1,
    )?;
    debug_assert!(extended_by == 1);
    Ok(buffer)
}

// HnswInitPage.
pub fn init_page(buffer: Buffer) {
    let mut pm = buf_page_mut(buffer);
    pm.init(HNSW_PAGE_OPAQUE_SIZE);
    page_opaque_init(buf_page_bytes_mut(buffer));
}

pub fn init_page_bytes(page: &mut [u8; types_core::BLCKSZ]) {
    // SAFETY: exclusive access to the registered image.
    let mut pm =
        unsafe { PageMut::from_raw(core::ptr::NonNull::new(page.as_mut_ptr()).unwrap()) };
    pm.init(HNSW_PAGE_OPAQUE_SIZE);
    page_opaque_init(page);
}

// Metapage contents start at pd_lower base (PageGetContents = MAXALIGNed header).
pub const PAGE_CONTENTS_OFF: usize = SIZE_OF_PAGE_HEADER;

pub fn read_meta(index: &Relation<'_>) -> PgResult<MetaPage> {
    let buf = bufmgr::ReadBuffer(index, HNSW_METAPAGE_BLKNO)?;
    LockBuffer(buf, BUFFER_LOCK_SHARE)?;
    let page = buf_page_bytes(buf);
    let meta = MetaPage::read(&page[PAGE_CONTENTS_OFF..PAGE_CONTENTS_OFF + METAPAGE_SIZE]);
    UnlockReleaseBuffer(buf)?;
    if meta.magic_number != HNSW_MAGIC_NUMBER {
        return Err(PgError::error("hnsw index is not valid").into());
    }
    Ok(meta)
}

pub struct EntryPoint {
    pub blkno: BlockNumber,
    pub offno: u16,
    pub level: u8,
}

pub fn meta_entry_point(meta: &MetaPage) -> Option<EntryPoint> {
    if meta.entry_blkno != INVALID_BLOCK {
        Some(EntryPoint {
            blkno: meta.entry_blkno,
            offno: meta.entry_offno,
            level: meta.entry_level as u8,
        })
    } else {
        None
    }
}

// HnswUpdateMetaPage.
pub fn update_meta_page(
    index: &Relation<'_>,
    update_entry: i32,
    entry_point: Option<(BlockNumber, u16, i16)>,
    insert_page: BlockNumber,
    fork_num: ForkNumber,
    building: bool,
) -> PgResult<()> {
    let buf = bufmgr::ReadBufferExtended(
        index,
        fork_num,
        HNSW_METAPAGE_BLKNO,
        types_storage::storage::ReadBufferMode::Normal,
        None,
    )?;
    LockBuffer(buf, BUFFER_LOCK_EXCLUSIVE)?;

    let apply = |contents: &mut [u8]| {
        let mut meta = MetaPage::read(&contents[..METAPAGE_SIZE]);
        if update_entry != 0 {
            match entry_point {
                None => {
                    meta.entry_blkno = INVALID_BLOCK;
                    meta.entry_offno = INVALID_OFFSET;
                    meta.entry_level = -1;
                }
                Some((blkno, offno, level)) => {
                    if level > meta.entry_level || update_entry == HNSW_UPDATE_ENTRY_ALWAYS {
                        meta.entry_blkno = blkno;
                        meta.entry_offno = offno;
                        meta.entry_level = level;
                    }
                }
            }
        }
        if insert_page != INVALID_BLOCK {
            meta.insert_page = insert_page;
        }
        meta.write(&mut contents[..METAPAGE_SIZE]);
    };

    if building {
        apply(&mut buf_page_bytes_mut(buf)[PAGE_CONTENTS_OFF..]);
        MarkBufferDirty(buf)?;
    } else {
        let scratch = mcx::MemoryContext::new_wholesale("hnsw meta xlog");
        let state = generic_xlog::GenericXLogStart(scratch.mcx(), index)?;
        let mut state = state;
        let page = state.register_buffer(buf, 0)?;
        apply(&mut page[PAGE_CONTENTS_OFF..]);
        generic_xlog::GenericXLogFinish(state)?;
    }
    UnlockReleaseBuffer(buf)?;
    Ok(())
}

// ---- element working set for on-disk operations ----

// Droppy payloads (nested PgVec) skip the no-drop arena helpers (skey_vec
// precedent); the bump arena still backs the allocation.
pub fn droppy_vec<'m, T>(mcx: Mcx<'m>, cap: usize) -> PgVec<'m, T> {
    let mut v: PgVec<'m, T> = PgVec::new_in(mcx);
    let _ = v.try_reserve(cap);
    v
}

pub struct Element<'t> {
    pub blkno: BlockNumber,
    pub offno: u16,
    pub level: u8,
    pub version: u8,
    pub deleted: u8,
    pub heaptids: [ItemPointerData; HNSW_HEAPTIDS],
    pub heaptids_len: u8,
    pub neighbor_page: BlockNumber,
    pub neighbor_offno: u16,
    pub value: Option<PgVec<'t, u8>>,
    // Per-layer neighbor lists (index level..0), populated only for the
    // element being inserted/repaired.
    pub neighbors: Option<PgVec<'t, NeighborArray<'t>>>,
}

#[derive(Clone, Copy)]
pub struct Candidate {
    pub element: u32,
    pub distance: f32,
    pub closer: bool,
}

pub struct NeighborArray<'t> {
    pub items: PgVec<'t, Candidate>,
    pub closer_set: bool,
}

pub struct ElementPool<'t> {
    pub mcx: Mcx<'t>,
    pub elems: PgVec<'t, Element<'t>>,
    // The index's block count as read_index_buffer_checked last read it; 0
    // until its first read. A pool serves one search (or resumed batch), one
    // insert or one vacuum repair, all of one index, so the count is read
    // about once per pool instead of once per page read.
    nblocks: Cell<BlockNumber>,
}

impl<'t> ElementPool<'t> {
    pub fn new(mcx: Mcx<'t>) -> Self {
        ElementPool { mcx, elems: droppy_vec(mcx, 16), nblocks: Cell::new(0) }
    }

    pub fn from_block(&mut self, blkno: BlockNumber, offno: u16) -> u32 {
        self.elems.push(Element {
            blkno,
            offno,
            level: 0,
            version: 0,
            deleted: 0,
            heaptids: [ItemPointerData::invalid(); HNSW_HEAPTIDS],
            heaptids_len: 0,
            neighbor_page: INVALID_BLOCK,
            neighbor_offno: INVALID_OFFSET,
            value: None,
            neighbors: None,
        });
        (self.elems.len() - 1) as u32
    }

    pub fn get(&self, id: u32) -> &Element<'t> {
        &self.elems[id as usize]
    }

    pub fn get_mut(&mut self, id: u32) -> &mut Element<'t> {
        &mut self.elems[id as usize]
    }

    pub fn value_datum(&self, id: u32) -> Datum {
        Datum::from_usize(
            self.elems[id as usize]
                .value
                .as_ref()
                .expect("element value loaded")
                .as_ptr() as usize,
        )
    }

    // A self-contained copy of a loaded element for the scan's w list and
    // discarded heap (C keeps HnswElement pointers into so->tmpCtx).
    pub fn scan_element(&self, id: u32, distance: f64) -> HnswScanElement {
        let e = self.get(id);
        HnswScanElement {
            blkno: e.blkno,
            offno: e.offno,
            level: e.level,
            version: e.version,
            heaptids: e.heaptids,
            heaptids_len: e.heaptids_len,
            neighbor_page: e.neighbor_page,
            neighbor_offno: e.neighbor_offno,
            distance,
        }
    }
}

// HnswGetDistance.
pub fn get_distance(support: &mut HnswSupport, a: Datum, b: Datum) -> PgResult<f64> {
    Ok(
        types_fmgr::function_call2_coll(&mut support.procinfo, support.collation, a, b)?
            .as_f64(),
    )
}

// HnswLoadElementFromTuple over a pool element.
pub fn load_element_from_tuple(
    pool: &mut ElementPool<'_>,
    id: u32,
    etup: &ElementTupleView<'_>,
    load_heaptids: bool,
    load_vec: bool,
) {
    let (npage, noff) = etup.neighbortid();
    let value = if load_vec {
        let img = etup.value_image();
        let mut v: PgVec<'_, u8> = mcx::vec_with_capacity_in_infallible(pool.mcx, img.len());
        let _ = mcx::vec_append_bytes(&mut v, img);
        Some(v)
    } else {
        None
    };
    let e = pool.get_mut(id);
    e.level = etup.level();
    e.deleted = etup.deleted();
    e.version = etup.version();
    e.neighbor_page = npage;
    e.neighbor_offno = noff;
    e.heaptids_len = 0;
    if load_heaptids {
        for i in 0..HNSW_HEAPTIDS {
            let tid = etup.heaptid_bytes(i);
            if !itemptr_is_valid(tid) {
                break;
            }
            e.heaptids[e.heaptids_len as usize] = ipd_from_bytes(tid);
            e.heaptids_len += 1;
        }
    }
    if load_vec {
        e.value = value;
    }
}

// Whether `blkno` lies below the index's block count. `known` is the count
// as last read; only a block at or past it re-reads the count (`nblocks`),
// once, before calling the block out of range: concurrent inserters extend
// the index during a scan, so a block past a stale count can be real. HNSW
// never truncates, so a block below a count once read is still in range.
fn block_in_range(
    blkno: BlockNumber,
    known: &Cell<BlockNumber>,
    nblocks: impl FnOnce() -> PgResult<BlockNumber>,
) -> PgResult<bool> {
    if blkno < known.get() {
        return Ok(true);
    }
    known.set(nblocks()?);
    Ok(blkno < known.get())
}

// Read an index block whose number came from an on-disk tuple. On-disk block
// numbers (element blkno decoded from a neighbor TID, and the element's
// neighbor_page) are untrusted: a crafted InvalidBlockNumber (0xFFFFFFFF)
// aliases P_NEW, which bufmgr interprets as an extend request, so passing it to
// ReadBuffer would silently extend the relation on a read path. Any block at or
// beyond the fork's block count is likewise corruption. Reject both with a
// catchable index-corruption error before touching the buffer manager.
// (pgrust-only; C pgvector calls ReadBuffer unchecked.) The block count is the
// pool's (block_in_range): reading it for every page went through smgr's
// process-wide nblocks cache and cost 14% of an HNSW search's CPU on x86-64
// (docs/superpowers/reports/perf-profile-2026-12-09.md).
fn read_index_buffer_checked(
    index: &Relation<'_>,
    known_nblocks: &Cell<BlockNumber>,
    blkno: BlockNumber,
) -> PgResult<Buffer> {
    if blkno == INVALID_BLOCK
        || !block_in_range(blkno, known_nblocks, || {
            bufmgr::RelationGetNumberOfBlocksInFork(index, ForkNumber::MAIN_FORKNUM)
        })?
    {
        return Err(PgError::error(format!(
            "hnsw index \"{}\" contains out-of-range block number {}",
            index.name(),
            blkno
        ))
        .with_sqlstate(types_error::ERRCODE_INDEX_CORRUPTED)
        .into());
    }
    bufmgr::ReadBuffer(index, blkno)
}

// HnswLoadElementImpl. Returns Some(id) when the element was (re)loaded.
#[allow(clippy::too_many_arguments)]
pub fn load_element(
    pool: &mut ElementPool<'_>,
    id: u32,
    distance: Option<&mut f64>,
    q: Option<Datum>,
    index: &Relation<'_>,
    support: &mut HnswSupport,
    load_vec: bool,
    max_distance: Option<f64>,
) -> PgResult<bool> {
    let (blkno, offno) = {
        let e = pool.get(id);
        (e.blkno, e.offno)
    };
    let buf = read_index_buffer_checked(index, &pool.nblocks, blkno)?;
    LockBuffer(buf, BUFFER_LOCK_SHARE)?;
    let page_bytes = buf_page_bytes(buf);
    // SAFETY: share lock held; PageRef borrows the locked page image.
    let page = unsafe {
        PageRef::from_raw(core::ptr::NonNull::new(page_bytes.as_ptr() as *mut u8).unwrap())
    };
    let etup = ElementTupleView { bytes: item_bytes(&page, offno) };
    debug_assert!(etup.tuple_type() == HNSW_ELEMENT_TUPLE_TYPE);
    if etup.deleted() != 0 {
        UnlockReleaseBuffer(buf)?;
        return Err(PgError::error("cannot load deleted element").into());
    }

    let mut dist_val = 0.0f64;
    let have_distance = if distance.is_some() {
        match q {
            None => {
                dist_val = 0.0;
                true
            }
            Some(qd) => {
                let vd = Datum::from_usize(etup.value_image().as_ptr() as usize);
                dist_val = get_distance(support, qd, vd)?;
                true
            }
        }
    } else {
        false
    };

    let loaded = if !have_distance || max_distance.is_none() || dist_val < max_distance.unwrap() {
        load_element_from_tuple(pool, id, &etup, true, load_vec);
        true
    } else {
        false
    };

    if let Some(d) = distance {
        *d = dist_val;
    }
    UnlockReleaseBuffer(buf)?;
    Ok(loaded)
}

// HnswLoadNeighborTids: copies layer-lc TIDs; false when version/count mismatch.
pub fn load_neighbor_tids(
    pool: &ElementPool<'_>,
    id: u32,
    indextids: &mut [[u8; 6]],
    index: &Relation<'_>,
    m: i32,
    lm: i32,
    lc: i32,
) -> PgResult<bool> {
    let e = pool.get(id);
    let buf = read_index_buffer_checked(index, &pool.nblocks, e.neighbor_page)?;
    LockBuffer(buf, BUFFER_LOCK_SHARE)?;
    let page_bytes = buf_page_bytes(buf);
    // SAFETY: share lock held.
    let page = unsafe {
        PageRef::from_raw(core::ptr::NonNull::new(page_bytes.as_ptr() as *mut u8).unwrap())
    };
    let ntup = NeighborTupleView { bytes: item_bytes(&page, e.neighbor_offno) };

    if ntup.version() != e.version || ntup.count() as i32 != (e.level as i32 + 2) * m {
        UnlockReleaseBuffer(buf)?;
        return Ok(false);
    }
    // start = mul_size(element->level - lc, m) (hnswutils.c:789, 0.8.6+). A
    // level below lc (corrupt metapage entry level) converts to a huge Size,
    // so mul_size raises instead of indexing out of bounds.
    let start = match mcx::mul_size((e.level as i32 - lc) as i64 as usize, m as usize) {
        Ok(s) => s,
        Err(err) => {
            UnlockReleaseBuffer(buf)?;
            return Err(err);
        }
    };
    for i in 0..lm as usize {
        indextids[i].copy_from_slice(ntup.indextid_bytes(start + i));
    }
    UnlockReleaseBuffer(buf)?;
    Ok(true)
}

pub struct SearchCandidate {
    pub element: u32,
    pub distance: f64,
}

// Search heaps over (distance, element). C's pairingheap_first is the
// comparator's maximum; the pairingheap crate reproduces C's merge order, so
// equal distances pop in C's order (which decides neighbor lists and the
// order of tied scan results).
pub type CandHeap = PairingHeap<(f64, u32), fn(&(f64, u32), &(f64, u32)) -> i32>;

// CompareNearestCandidates (hnswutils.c:632-641): the nearest candidate first.
pub fn compare_nearest_candidates(a: &(f64, u32), b: &(f64, u32)) -> i32 {
    if a.0 < b.0 {
        1
    } else if a.0 > b.0 {
        -1
    } else {
        0
    }
}

// CompareFurthestCandidates (hnswutils.c:662-671): the furthest candidate first.
pub fn compare_furthest_candidates(a: &(f64, u32), b: &(f64, u32)) -> i32 {
    if a.0 < b.0 {
        -1
    } else if a.0 > b.0 {
        1
    } else {
        0
    }
}

// pairingheap_allocate(CompareNearestCandidates) (hnswutils.c:831).
pub fn nearest_candidate_heap() -> CandHeap {
    CandHeap::new(compare_nearest_candidates)
}

// pairingheap_allocate(CompareFurthestCandidates) (hnswutils.c:832).
pub fn furthest_candidate_heap() -> CandHeap {
    CandHeap::new(compare_furthest_candidates)
}

pub struct SearchStats {
    pub tuples: i64,
    pub visited_inserts: i64,
}

// HnswSearchLayer (on-disk form, index != NULL; hnswutils.c:828-990). Returns
// w emptied from the furthest-first heap: furthest first, nearest last (C list
// order). `visited: None` is C's v == NULL (a local set, always initialized);
// `discarded` is C's pairingheap **discarded, allocated at InitVisited.
// `tmp_ctx` (scans only) is charged at C's tmpCtx allocation points; the
// caller charges the returned w list (C's final lappends).
#[allow(clippy::too_many_arguments)]
pub fn search_layer_disk<'t>(
    pool: &mut ElementPool<'t>,
    q: Option<Datum>,
    ep: PgVec<'t, SearchCandidate>,
    ef: i32,
    lc: i32,
    index: &Relation<'_>,
    support: &mut HnswSupport,
    m: i32,
    inserting: bool,
    skip_element: Option<(BlockNumber, u16)>,
    visited: Option<&mut Option<TidHash>>,
    discarded: Option<&mut Option<ScanDiscardedHeap>>,
    init_visited: bool,
    mut tuples: Option<&mut i64>,
    mut tmp_ctx: Option<&mut AllocSetModel>,
) -> PgResult<PgVec<'t, SearchCandidate>> {
    let lm = hnsw_get_layer_m(m, lc);
    // pairingheap_allocate C and W; palloc_array_checked(HnswUnvisited, lm)
    // (hnswutils.c:831-832, 839).
    if let Some(mem) = tmp_ctx.as_deref_mut() {
        mem.palloc(PAIRINGHEAP_SIZE);
        mem.palloc(PAIRINGHEAP_SIZE);
        mem.palloc(HNSW_UNVISITED_SIZE * lm as usize);
    }
    let mut c_heap = nearest_candidate_heap();
    let mut w_heap = furthest_candidate_heap();
    let mut wlen: i32 = 0;

    // v == NULL: a local set, always initialized (hnswutils.c:843-847).
    let mut local_visited: Option<TidHash> = None;
    let (visited, init_visited) = match visited {
        Some(v) => (v, init_visited),
        None => (&mut local_visited, true),
    };
    let mut discarded = discarded;
    if init_visited {
        // InitVisited (hnswutils.c:849-855, 677-680): tidhash_create(ef * m * 2).
        *visited = Some(TidHash::create((ef * m * 2) as u32, tmp_ctx.as_deref_mut()));
        if let Some(slot) = discarded.as_deref_mut() {
            if let Some(mem) = tmp_ctx.as_deref_mut() {
                mem.palloc(PAIRINGHEAP_SIZE);
            }
            *slot = Some(new_scan_discarded_heap());
        }
    }
    let visited = visited.as_mut().expect("visited set initialized");
    let mut discarded: Option<&mut ScanDiscardedHeap> =
        discarded.map(|slot| slot.as_mut().expect("discarded heap allocated at InitVisited"));

    // CountElement: skip elements being deleted when vacuuming.
    let count_element = |pool: &ElementPool<'_>, e: u32| -> bool {
        if skip_element.is_none() {
            return true;
        }
        pool.get(e).heaptids_len != 0
    };

    for sc in ep.iter() {
        if init_visited {
            // AddToVisited (hnswutils.c:870-877).
            let e = pool.get(sc.element);
            visited.insert(e.blkno, e.offno, tmp_ctx.as_deref_mut());
            if let Some(t) = tuples.as_deref_mut() {
                *t += 1;
            }
        }
        c_heap.add((sc.distance, sc.element));
        w_heap.add((sc.distance, sc.element));
        if count_element(pool, sc.element) {
            wlen += 1;
        }
    }
    drop(ep);

    let mut unvisited: Vec<(BlockNumber, u16)> = ::mcx::std_vec_with_capacity("pgvector_hnsw", lm as usize)?;
    let mut tidbuf = [[0u8; 6]; 200];

    while let Some((c_dist, c_elem)) = c_heap.remove_first() {
        let (f_dist, _) = *w_heap.first().expect("W nonempty while C nonempty");
        if c_dist > f_dist {
            break;
        }

        // HnswLoadUnvisitedFromDisk (hnswutils.c:800-822).
        unvisited.clear();
        if load_neighbor_tids(pool, c_elem, &mut tidbuf[..lm as usize], index, m, lm, lc)? {
            for tid in tidbuf[..lm as usize].iter() {
                if !itemptr_is_valid(tid) {
                    break;
                }
                let (blkno, offno) = itemptr_decode(tid);
                if !visited.insert(blkno, offno, tmp_ctx.as_deref_mut()) {
                    unvisited.push((blkno, offno));
                }
            }
        }

        if let Some(t) = tuples.as_deref_mut() {
            *t += unvisited.len() as i64;
        }

        for &(blkno, offno) in unvisited.iter() {
            let always_add = wlen < ef;
            let (f_dist, _) = *w_heap.first().expect("W nonempty");

            let id = pool.from_block(blkno, offno);
            let mut e_distance = 0.0f64;
            let max_distance = if always_add || discarded.is_some() {
                None
            } else {
                Some(f_dist)
            };
            let loaded = load_element(
                pool,
                id,
                Some(&mut e_distance),
                q,
                index,
                support,
                inserting,
                max_distance,
            )?;
            if !loaded {
                continue;
            }
            // HnswInitElementFromBlock for a loaded element (hnswutils.c:567-570).
            if let Some(mem) = tmp_ctx.as_deref_mut() {
                mem.palloc(HNSW_ELEMENT_DATA_SIZE);
            }

            if !(e_distance < f_dist || always_add) {
                if let Some(dh) = discarded.as_deref_mut() {
                    // HnswInitSearchCandidate (hnswutils.c:944).
                    if let Some(mem) = tmp_ctx.as_deref_mut() {
                        mem.palloc(HNSW_SEARCH_CANDIDATE_SIZE);
                    }
                    dh.add(pool.scan_element(id, e_distance));
                }
                continue;
            }

            // Make robust to issues.
            if (pool.get(id).level as i32) < lc {
                continue;
            }

            // HnswInitSearchCandidate (hnswutils.c:956).
            if let Some(mem) = tmp_ctx.as_deref_mut() {
                mem.palloc(HNSW_SEARCH_CANDIDATE_SIZE);
            }
            c_heap.add((e_distance, id));
            w_heap.add((e_distance, id));

            if count_element(pool, id) {
                wlen += 1;
                if wlen > ef {
                    let (d_dist, d_elem) = w_heap.remove_first().expect("W nonempty");
                    if let Some(dh) = discarded.as_deref_mut() {
                        dh.add(pool.scan_element(d_elem, d_dist));
                    }
                }
            }
        }
    }

    let mut w: PgVec<'t, SearchCandidate> = mcx::vec_with_capacity_in_infallible(pool.mcx, 0);
    while let Some((d, x)) = w_heap.remove_first() {
        w.push(SearchCandidate { element: x, distance: d });
    }
    Ok(w)
}

// CheckElementCloser.
fn check_element_closer(
    pool: &ElementPool<'_>,
    e: &Candidate,
    r: &[Candidate],
    support: &mut HnswSupport,
) -> PgResult<bool> {
    let e_value = pool.value_datum(e.element);
    for ri in r {
        let ri_value = pool.value_datum(ri.element);
        let distance = get_distance(support, e_value, ri_value)? as f32;
        if distance <= e.distance {
            return Ok(false);
        }
    }
    Ok(true)
}

// SelectNeighbors (algorithm 4). `c` is consumed; result ordered as C's r.
// DIVERGENCE (tie order only): with sort_candidates, C breaks equal distances
// by raw element POINTER when base == NULL (CompareCandidateDistances,
// hnswutils.c:1007-1011), smaller address first; pgrust ranks by element id
// (pool order). On an on-disk insert (HnswUpdateConnection from
// GetUpdateIndex, hnswinsert.c:441) the new element sits in insertCtx
// (AllocSet, hnswinsert.c:788) and the loaded neighbors in updateCtx
// (Generation, hnswinsert.c:551): their relative addresses vary per run, so
// C's own tie order is not reproducible. pgrust always ranks the new element
// (lowest id) first, C's usual outcome; bytecmp insert_grid is opt-in.
#[allow(clippy::too_many_arguments)]
pub fn select_neighbors(
    pool: &ElementPool<'_>,
    c: &[Candidate],
    lm: i32,
    support: &mut HnswSupport,
    closer_set: &mut bool,
    new_candidate: Option<usize>,
    mut pruned: Option<&mut Option<Candidate>>,
    sort_candidates: bool,
    out: &mut Vec<Candidate>,
) -> PgResult<()> {
    out.clear();
    if c.len() as i32 <= lm {
        out.extend_from_slice(c);
        return Ok(());
    }

    let mut w: Vec<Candidate> = ::mcx::std_vec_from_slice("pgvector_hnsw", &c)?;
    let mut w_is_new: Vec<bool> = ::mcx::std_vec_from_elem("pgvector_hnsw", false, w.len())?;
    if let Some(nc) = new_candidate {
        w_is_new[nc] = true;
    }

    // C sorts desc by (distance, element) and pops from the back (nearest first).
    if sort_candidates {
        let mut order: Vec<usize> = (0..w.len()).collect();
        order.sort_by(|&a, &b| {
            w[b].distance
                .partial_cmp(&w[a].distance)
                .unwrap_or(core::cmp::Ordering::Equal)
                .then_with(|| w[b].element.cmp(&w[a].element))
        });
        let neww: Vec<Candidate> = order.iter().map(|&i| w[i]).collect();
        let newn: Vec<bool> = order.iter().map(|&i| w_is_new[i]).collect();
        w = neww;
        w_is_new = newn;
    }

    let must_calculate = !*closer_set;
    let mut wd: Vec<Candidate> = ::mcx::std_vec_with_capacity("pgvector_hnsw", w.len())?;
    let mut added: Vec<Candidate> = Vec::new();
    let mut removed_any = false;

    while !w.is_empty() && (out.len() as i32) < lm {
        let mut e = w.pop().expect("nonempty");
        let e_is_new = w_is_new.pop().expect("nonempty");

        if must_calculate {
            e.closer = check_element_closer(pool, &e, out, support)?;
        } else if !added.is_empty() {
            if e.closer {
                e.closer = check_element_closer(pool, &e, &added, support)?;
                if !e.closer {
                    removed_any = true;
                }
            } else if removed_any {
                e.closer = check_element_closer(pool, &e, out, support)?;
                if e.closer {
                    added.push(e);
                }
            }
        } else if e_is_new {
            e.closer = check_element_closer(pool, &e, out, support)?;
            if e.closer {
                added.push(e);
            }
        }

        if e.closer {
            out.push(e);
        } else {
            wd.push(e);
        }
    }

    *closer_set = sort_candidates;

    let mut wdoff = 0usize;
    while wdoff < wd.len() && (out.len() as i32) < lm {
        out.push(wd[wdoff]);
        wdoff += 1;
    }

    if let Some(p) = pruned.as_deref_mut() {
        if wdoff < wd.len() {
            *p = Some(wd[wdoff]);
        } else {
            *p = w.first().copied();
        }
    }
    Ok(())
}

// HnswUpdateConnection over a loaded NeighborArray (items in std scratch).
#[allow(clippy::too_many_arguments)]
pub fn update_connection(
    pool: &ElementPool<'_>,
    neighbors: &mut Vec<Candidate>,
    closer_set: &mut bool,
    new_element: u32,
    distance: f32,
    lm: i32,
    update_idx: Option<&mut i32>,
    support: &mut HnswSupport,
) -> PgResult<()> {
    let new_hc = Candidate { element: new_element, distance, closer: false };
    if (neighbors.len() as i32) < lm {
        neighbors.push(new_hc);
        if let Some(u) = update_idx {
            *u = -2;
        }
        return Ok(());
    }

    let mut c: Vec<Candidate> = neighbors.clone();
    c.push(new_hc);
    let new_idx = c.len() - 1;
    let mut pruned: Option<Candidate> = None;
    let mut selected: Vec<Candidate> = Vec::new();
    select_neighbors(
        pool,
        &c,
        lm,
        support,
        closer_set,
        Some(new_idx),
        Some(&mut pruned),
        true,
        &mut selected,
    )?;

    let Some(pruned) = pruned else { return Ok(()) };
    for i in 0..neighbors.len() {
        if neighbors[i].element == pruned.element {
            neighbors[i] = new_hc;
            if let Some(u) = update_idx {
                *u = i as i32;
            }
            break;
        }
    }
    Ok(())
}

// HnswSetElementTuple: serialize the element tuple bytes.
pub fn set_element_tuple(buf: &mut Vec<u8>, pool: &ElementPool<'_>, id: u32) -> PgResult<()> {
    let e = pool.get(id);
    let value = e.value.as_ref().expect("value loaded");
    let size = element_tuple_size(value.len());
    buf.clear();
    ::mcx::std_vec_resize("pgvector_hnsw", buf, size, 0)?;
    buf[0] = HNSW_ELEMENT_TUPLE_TYPE;
    buf[1] = e.level;
    buf[2] = 0;
    buf[3] = e.version;
    for i in 0..HNSW_HEAPTIDS {
        let b = if i < e.heaptids_len as usize {
            ipd_to_bytes(&e.heaptids[i])
        } else {
            itemptr_encode(INVALID_BLOCK, INVALID_OFFSET)
        };
        buf[4 + i * 6..4 + i * 6 + 6].copy_from_slice(&b);
    }
    buf[4 + HNSW_HEAPTIDS * 6..4 + HNSW_HEAPTIDS * 6 + 6]
        .copy_from_slice(&itemptr_encode(e.neighbor_page, e.neighbor_offno));
    buf[ELEMENT_DATA_OFFSET..ELEMENT_DATA_OFFSET + value.len()].copy_from_slice(value);
    Ok(())
}

// HnswSetNeighborTuple.
pub fn set_neighbor_tuple(buf: &mut Vec<u8>, pool: &ElementPool<'_>, id: u32, m: i32) -> PgResult<()> {
    let e = pool.get(id);
    let neighbors = e.neighbors.as_ref().expect("neighbors set");
    let size = neighbor_tuple_size(e.level, m);
    buf.clear();
    ::mcx::std_vec_resize("pgvector_hnsw", buf, size, 0)?;
    buf[0] = HNSW_NEIGHBOR_TUPLE_TYPE;
    buf[1] = e.version;
    let mut idx = 0usize;
    for lc in (0..=e.level as i32).rev() {
        let na = &neighbors[(e.level as i32 - lc) as usize];
        let lm = hnsw_get_layer_m(m, lc);
        for i in 0..lm as usize {
            let b = if i < na.items.len() {
                let ne = pool.get(na.items[i].element);
                itemptr_encode(ne.blkno, ne.offno)
            } else {
                itemptr_encode(INVALID_BLOCK, INVALID_OFFSET)
            };
            buf[NEIGHBOR_TIDS_OFFSET + idx * 6..NEIGHBOR_TIDS_OFFSET + idx * 6 + 6]
                .copy_from_slice(&b);
            idx += 1;
        }
    }
    buf[2..4].copy_from_slice(&(idx as u16).to_ne_bytes());
    Ok(())
}

// HnswFindElementNeighbors (algorithm 1, on-disk form). Fills e.neighbors.
#[allow(clippy::too_many_arguments)]
pub fn find_element_neighbors<'t>(
    pool: &mut ElementPool<'t>,
    element: u32,
    entry_point: Option<u32>,
    index: &Relation<'_>,
    support: &mut HnswSupport,
    m: i32,
    mut ef_construction: i32,
    existing: bool,
) -> PgResult<()> {
    let level = pool.get(element).level as i32;
    let skip = if existing {
        let e = pool.get(element);
        Some((e.blkno, e.offno))
    } else {
        None
    };
    let q = Some(pool.value_datum(element));

    // Allocate the per-layer neighbor arrays (HnswInitNeighbors).
    {
        let pmcx = pool.mcx;
        let mut arrays: PgVec<'t, NeighborArray<'t>> = droppy_vec(pmcx, (level + 1) as usize);
        for lc in (0..=level).rev() {
            let lm = hnsw_get_layer_m(m, lc);
            arrays.push(NeighborArray {
                items: mcx::vec_with_capacity_in_infallible(pmcx, lm as usize),
                closer_set: false,
            });
        }
        pool.get_mut(element).neighbors = Some(arrays);
    }

    let Some(entry_point) = entry_point else { return Ok(()) };

    // HnswEntryCandidate (loadVec = true).
    let mut ep_dist = 0.0f64;
    load_element(pool, entry_point, Some(&mut ep_dist), q, index, support, true, None)?;
    let entry_level = pool.get(entry_point).level as i32;

    let mut ep: PgVec<'_, SearchCandidate> = mcx::vec_with_capacity_in_infallible(pool.mcx, 1);
    ep.push(SearchCandidate { element: entry_point, distance: ep_dist });

    let mut lc = entry_level;
    while lc >= level + 1 {
        ep = search_layer_disk(
            pool, q, ep, 1, lc, index, support, m, true, skip, None, None, true, None, None,
        )?;
        lc -= 1;
    }

    let level = level.min(entry_level);
    if existing {
        ef_construction += 1;
    }

    let mut lc = level;
    loop {
        let lm = hnsw_get_layer_m(m, lc);
        let w = search_layer_disk(
            pool,
            q,
            ep,
            ef_construction,
            lc,
            index,
            support,
            m,
            true,
            skip,
            None,
            None,
            true,
            None,
            None,
        )?;

        // Convert search candidates to candidates; RemoveElements (disk form).
        let mut lw: Vec<Candidate> = ::mcx::std_vec_with_capacity("pgvector_hnsw", w.len())?;
        for sc in w.iter() {
            let hce = pool.get(sc.element);
            if let Some((sb, so)) = skip {
                if hce.blkno == sb && hce.offno == so {
                    continue;
                }
            }
            if hce.heaptids_len == 0 {
                continue;
            }
            lw.push(Candidate {
                element: sc.element,
                distance: sc.distance as f32,
                closer: false,
            });
        }

        let mut selected: Vec<Candidate> = Vec::new();
        let mut closer_set = {
            let layer_idx = (pool.get(element).level as i32 - lc) as usize;
            pool.get(element).neighbors.as_ref().expect("init")[layer_idx].closer_set
        };
        select_neighbors(
            pool,
            &lw,
            lm,
            support,
            &mut closer_set,
            None,
            None,
            false,
            &mut selected,
        )?;

        {
            let pmcx = pool.mcx;
            let layer_idx = (pool.get(element).level as i32 - lc) as usize;
            let mut items: PgVec<'t, Candidate> =
                mcx::vec_with_capacity_in_infallible(pmcx, selected.len());
            for cand in selected.iter() {
                items.push(*cand);
            }
            let e = pool.get_mut(element);
            let na = &mut e.neighbors.as_mut().expect("init")[layer_idx];
            na.items = items;
            na.closer_set = closer_set;
        }

        ep = w;
        if lc == 0 {
            break;
        }
        lc -= 1;
    }
    Ok(())
}

pub fn relation_needs_wal(rel: &Relation<'_>) -> bool {
    rel.is_permanent()
        && (transam_xlog_seams::xlog_standby_info_active::call()
            || (rel.rd_createSubid.get() == types_core::InvalidSubTransactionId
                && rel.rd_firstRelfilelocatorSubid.get()
                    == types_core::InvalidSubTransactionId))
}

pub fn heaptid_valid(t: &ItemPointerData) -> bool {
    ItemPointerIsValid(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    use pgvector::halfutils::{float4_to_half_unchecked, half_to_float4};
    use pgvector::halfvec::{HalfBuilder, HalfView};
    use pgvector::sparsevec::{SparseBuilder, SparseView};
    use pgvector::vec::{VecBuilder, VecView};
    use types_core::InvalidOid;

    // A bit(len) varlena image: 4-byte header, i32 bit length, the bytes.
    fn bit_image(bits: &[u8], len: i32) -> Vec<u8> {
        let mut img = vec![0u8; 8 + bits.len()];
        let hdr = ((img.len() as u32) << 2).to_ne_bytes();
        img[0..4].copy_from_slice(&hdr);
        img[4..8].copy_from_slice(&len.to_ne_bytes());
        img[8..].copy_from_slice(bits);
        img
    }

    fn sparse<'m>(m: Mcx<'m>, dim: i32, idx: &[i32], vals: &[f32]) -> PgVec<'m, u8> {
        let mut b = SparseBuilder::new(m, dim, idx.len()).unwrap();
        for (i, (x, v)) in idx.iter().zip(vals).enumerate() {
            b.set_index(i, *x);
            b.set_value(i, *v);
        }
        b.image()
    }

    // HnswGetTypeInfo's tables (hnswutils.c:1398-1458): max dimensions, and
    // which types normalize and check values. Only pgvector's three support
    // symbols resolve (Review Focus 4).
    #[test]
    fn type_info_resolves_only_pgvector_symbols() {
        assert_eq!(VECTOR_TYPE_INFO.max_dimensions, 2000);
        assert!(VECTOR_TYPE_INFO.normalize.is_some() && VECTOR_TYPE_INFO.check_value.is_none());
        let h = hnsw_type_info_for_symbol("hnsw_halfvec_support").unwrap();
        assert!(core::ptr::eq(h, &HALFVEC_TYPE_INFO));
        assert_eq!(h.max_dimensions, 4000);
        assert!(h.normalize.is_some() && h.check_value.is_none());
        let b = hnsw_type_info_for_symbol("hnsw_bit_support").unwrap();
        assert!(core::ptr::eq(b, &BIT_TYPE_INFO));
        assert_eq!(b.max_dimensions, 64000);
        assert!(b.normalize.is_none() && b.check_value.is_none());
        let s = hnsw_type_info_for_symbol("hnsw_sparsevec_support").unwrap();
        assert!(core::ptr::eq(s, &SPARSEVEC_TYPE_INFO));
        assert_eq!(s.max_dimensions, 1_000_000_000);
        assert!(s.normalize.is_some() && s.check_value.is_some());
        for other in ["hnswhandler", "ivfflat_halfvec_support", "textin", ""] {
            assert!(hnsw_type_info_for_symbol(other).is_none(), "{other}");
        }
    }

    // HnswCheckDim (hnswutils.c:1365-1374) through each type's dimensions
    // function: ERRCODE_DATA_EXCEPTION and C's text. Its build and insert
    // calls are unreachable from SQL, so these pin them.
    #[test]
    fn hnsw_check_dim_matches_c() {
        let ctx = mcx::MemoryContext::new("hnsw-test");
        let m = ctx.mcx();
        let vimg = VecBuilder::new(m, 2).unwrap().image();
        let himg = HalfBuilder::new(m, 2).unwrap().image();
        let simg = sparse(m, 2, &[1], &[1.0]);
        let bimg = bit_image(&[0b1100_0000], 2);
        let typed: [(&HnswTypeInfo, &[u8]); 4] = [
            (&VECTOR_TYPE_INFO, &vimg[..]),
            (&HALFVEC_TYPE_INFO, &himg[..]),
            (&SPARSEVEC_TYPE_INFO, &simg[..]),
            (&BIT_TYPE_INFO, &bimg[..]),
        ];
        for (info, img) in typed {
            let d = Datum::from_usize(img.as_ptr() as usize);
            assert!(hnsw_check_dim(2, info, InvalidOid, m, d).is_ok());
            let e = hnsw_check_dim(3, info, InvalidOid, m, d).unwrap_err();
            assert_eq!(e.message(), "expected 3 dimensions, not 2");
            assert_eq!(e.sqlstate(), types_error::ERRCODE_DATA_EXCEPTION);
        }
    }

    // SparsevecCheckValue (hnswutils.c:1384-1393): at most HNSW_MAX_NNZ
    // non-zero elements (Review Focus 3).
    #[test]
    fn sparsevec_check_value_caps_at_1000() {
        let ctx = mcx::MemoryContext::new("hnsw-test");
        let m = ctx.mcx();
        let of = |nnz: usize| {
            let idx: Vec<i32> = (0..nnz as i32).collect();
            sparse(m, 2000, &idx, &vec![1.0; nnz])
        };
        let check = SPARSEVEC_TYPE_INFO.check_value.unwrap();
        assert!(check(&of(1000)).is_ok());
        let e = check(&of(1001)).unwrap_err();
        assert_eq!(e.message(), "sparsevec cannot have more than 1000 non-zero elements for hnsw index");
        assert_eq!(e.sqlstate(), types_error::ERRCODE_PROGRAM_LIMIT_EXCEEDED);
    }

    // HnswNormValue (hnswutils.c:164-168) dispatches to each type's
    // l2_normalize. sparsevec drops elements that normalize to zero
    // (sparsevec.c:1130-1154, Review Focus 2); bit has no normalize.
    #[test]
    fn hnsw_norm_value_dispatches_by_type() {
        let ctx = mcx::MemoryContext::new("hnsw-test");
        let m = ctx.mcx();
        let mut v = VecBuilder::new(m, 2).unwrap();
        v.set(0, 3.0);
        v.set(1, 4.0);
        let out = hnsw_norm_value(&VECTOR_TYPE_INFO, InvalidOid, m, &v.image()).unwrap();
        let view = VecView::from_payload(&out[4..]).unwrap();
        assert_eq!((view.x(0), view.x(1)), (0.6, 0.8));

        let mut h = HalfBuilder::new(m, 2).unwrap();
        h.set(0, float4_to_half_unchecked(3.0));
        h.set(1, float4_to_half_unchecked(4.0));
        let out = hnsw_norm_value(&HALFVEC_TYPE_INFO, InvalidOid, m, &h.image()).unwrap();
        let view = HalfView::from_payload(&out[4..]).unwrap();
        assert_eq!((view.x(0), view.x(1)), (float4_to_half_unchecked(0.6), float4_to_half_unchecked(0.8)));
        assert_eq!(half_to_float4(view.x(0)), 0.600_097_66);

        let out = hnsw_norm_value(&SPARSEVEC_TYPE_INFO, InvalidOid, m, &sparse(m, 2, &[0, 1], &[3.0, 4.0])).unwrap();
        let view = SparseView::from_payload(&out[4..]).unwrap();
        assert_eq!((view.nnz(), view.value(0), view.value(1)), (2, 0.6, 0.8));
        // 1e-30 / 3e38 underflows to zero, so normalization drops it.
        let input = sparse(m, 3, &[0, 2], &[3e38, 1e-30]);
        let out = hnsw_norm_value(&SPARSEVEC_TYPE_INFO, InvalidOid, m, &input).unwrap();
        let view = SparseView::from_payload(&out[4..]).unwrap();
        assert_eq!((view.nnz(), view.index(0), view.value(0)), (1, 0, 1.0));
        assert_eq!(out.len(), input.len() - 8);

        let e = hnsw_norm_value(&BIT_TYPE_INFO, InvalidOid, m, &bit_image(&[0x80], 1)).unwrap_err();
        assert_eq!(e.message(), "hnsw type info has no normalize function");
    }

    // pairingheap_first is the comparator's maximum: C pops the nearest
    // candidate (CompareNearestCandidates, hnswutils.c:632) and W the furthest
    // (CompareFurthestCandidates, hnswutils.c:662).
    #[test]
    fn candidate_heaps_pop_in_c_order() {
        let mut c = nearest_candidate_heap();
        let mut w = furthest_candidate_heap();
        for (d, e) in [(2.0, 1u32), (1.0, 2), (3.0, 3)] {
            c.add((d, e));
            w.add((d, e));
        }
        assert_eq!(c.remove_first(), Some((1.0, 2)));
        assert_eq!(w.remove_first(), Some((3.0, 3)));
        assert_eq!(w.first(), Some(&(2.0, 1)));
    }

    // A block past the cached count that a concurrent inserter added since it
    // was read: the count is re-read once and the block is served.
    #[test]
    fn block_past_stale_count_is_in_range_after_refresh() {
        let known = Cell::new(3);
        assert!(block_in_range(4, &known, || Ok(5)).unwrap());
        assert_eq!(known.get(), 5);
        // The refreshed count serves the next read without another refresh.
        assert!(block_in_range(4, &known, || panic!("must not re-read")).unwrap());
    }

    // A block past the real count is still out of range after the refresh.
    #[test]
    fn block_past_real_count_is_out_of_range() {
        let known = Cell::new(3);
        assert!(!block_in_range(5, &known, || Ok(5)).unwrap());
        assert!(!block_in_range(9, &known, || Ok(5)).unwrap());
        assert_eq!(known.get(), 5);
    }

    // A pool starts at 0, so its first read reads the count; below the
    // cached count nothing is re-read, and a failed re-read propagates.
    #[test]
    fn block_count_read_lazily_and_errors_propagate() {
        let pool_ctx = mcx::MemoryContext::new("hnsw-test");
        let pool = ElementPool::new(pool_ctx.mcx());
        assert_eq!(pool.nblocks.get(), 0);
        assert!(block_in_range(0, &pool.nblocks, || Ok(1)).unwrap());
        assert!(block_in_range(0, &pool.nblocks, || panic!("must not re-read")).unwrap());
        let e = block_in_range(1, &pool.nblocks, || Err(PgError::error("smgr failed").into()))
            .unwrap_err();
        assert_eq!(e.message(), "smgr failed");
    }
}
