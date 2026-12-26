/* Thin ABI-stable C shim over vendored libmdbx (Apache-2.0).
 * Keeps Rust FFI free of C struct layout / enum value assumptions across
 * x86_64, aarch64, and non-Linux targets, with zero bindgen requirement.
 *
 * Changes to mdbx.c (keep them when the amalgamation is replaced):
 *
 * - JATO_MDBX_TRANSIENT_LCK uses asynchronous writeback of the lock
 *   header in lck_setup_locked when an exclusive opener of an existing
 *   database on Linux Btrfs finds an empty lock file after a steady
 *   close or a same-boot hint left by an orderly last close with pending
 *   pages. Only the last holder, after destroying both mutexes, writes
 *   the hint into unused alignment padding. Every exclusive opener
 *   clears it when resetting the header. An interrupted run leaves no
 *   hint. Database pages, checkpointing and recovery are unchanged.
 *
 * - JATO_MDBX_LOCKS_ACROSS_PID_NAMESPACES, which build.rs defines, leaves
 *   PTHREAD_PRIO_INHERIT and PTHREAD_MUTEX_ERRORCHECK off the two mutexes
 *   kept in the lock file (lck_init: the reader table's and the
 *   writer's). One index is shared by processes in different PID
 *   namespaces (sandboxes, containers), and both go by thread ids, which
 *   mean something in the owner's namespace only. With priority
 *   inheritance a waiter has the kernel look the owner up by that id
 *   (FUTEX_LOCK_PI): the kernel finds nobody (ESRCH, at which glibc ends
 *   the process: "assertion failed: e != ESRCH || !robust") or somebody
 *   else, and an owner that unlocks hands the lock on under the id its
 *   own namespace has for the waiter, which the waiter does not know as
 *   its own: its unlock is refused (EPERM: "lck_rdt_unlock() failed: err
 *   1"). An
 *   error-checking mutex answers EDEADLK to a waiter whose own id equals
 *   the owner's. The mutexes stay robust and shared: an owner that dies
 *   is still found out by the kernel, which compares the id inside the
 *   dying owner's own namespace.
 *
 *   The kind of a mutex is kept in the lock file by the process that made
 *   it, the first to open the index while nobody else has it open. A
 *   process built this way still follows the older kind in a lock file it
 *   found in use, and the reverse.
 *
 *   On Linux two writable environments can also see the same getpid().
 *   A process used to get EAGAIN taking its data file byte, or could
 *   confuse a peer's reader slot with its own. Keep env->pid for fork
 *   checks. Use env->lock_pid for data and reader lock bytes and reader
 *   slots. The exclusive opener owns all bytes until downgrade. A shared
 *   opener claims a free byte above the range older clients use before
 *   it can register a reader. Clear abandoned slots on first registration
 *   under the reader mutex and exclusive locks on both bytes, before
 *   reusing a crashed reader's ID. Reader checks still consult the kernel
 *   on the corresponding byte, including for older clients. No change
 *   to the on-disk formats or to the mutex protocol.
 *
 * - JATO_MDBX_LOCKS_OUTLIVE_AN_UNSTEADY_CLOSE, which build.rs defines,
 *   leaves both mutexes in a lock file that the last process to close
 *   does not truncate (lck_destroy), which is every close with commits
 *   not yet made steady, and so nearly every close of Jato's. Two or
 *   more processes that wait for such a close are let in together when
 *   it ends, each finds the other on the first byte and none takes the
 *   file for itself (lck_seize), so nobody makes the mutexes anew. With
 *   the mutexes destroyed every transaction of theirs was refused
 *   (EINVAL from pthread_mutex_lock, MDBX_PANIC after it) until all of
 *   them had closed at one moment. A truncated file tells them (the
 *   size is looked at in check_fstat), a kept one cannot. Whoever joins
 *   a kept file clears the idle hint, so that only a last close in good
 *   order leaves one. jato_mdbx_test_close_as_before() has a test close
 *   as an earlier Jato did, which other processes can still do.
 *
 * - JATO_MDBX_DATA_LOCK_GOES_FIRST, which build.rs defines, has a closing
 *   process give up its lock on the data file before it closes the lock
 *   file (lck_destroy). The data file is unmapped only later, in
 *   env_close(), and until then a lock of the open file outlives its
 *   descriptor. In between the lock file was free and all of the data
 *   file still locked by the last process to close. One process that
 *   opened the index then tried again until the mapping was gone. Two or
 *   more found one another on the lock file, then no byte of the data
 *   file free to say that they are there, and were refused (EAGAIN:
 *   "Resource temporarily unavailable"). Env::open() comes back for that
 *   error, because a process of an earlier Jato still closes that way.
 *   jato_mdbx_test_linger() has a test stay in between.
 *
 * - JATO_MDBX_KNOWS_LOCAL_FILESYSTEMS, which build.rs defines, leaves the
 *   list of mounts alone where statfs() already says that the filesystem
 *   is a local one (osal_check_fs_local). The original goes through every
 *   mount and asks about its directory until one is the data file's
 *   device. A Btrfs subvolume, as a new cache of Jato's is one, has a
 *   device of its own that no mount has, so all of them were asked about,
 *   by every process that opens the index. Where a build script starts
 *   such a process, for a C compiler, they became what the build had
 *   looked at: a disk taken out or a session that ended was reason
 *   enough not to put the build back.
 *
 * - JATO_MDBX_PAGES_COUNT_AS_USED, which build.rs defines, asks for
 *   MADV_NORMAL where MDBX_NORDAHEAD asks for MADV_RANDOM
 *   (dxb_set_readahead). Linux takes what is read through a mapping
 *   under MADV_RANDOM for pages that nobody comes back to: they are not
 *   marked as used, neither while they are mapped nor when they are
 *   unmapped (vma_has_recency), and are the first to go. On a host whose
 *   builds write 2 GB a second, 12.7 GB of an index just read into memory
 *   were 0.7 GB half a minute later, while 30 GB were free, and every
 *   lookup read its pages from the disk again, one page at a time.
 *   Under MADV_NORMAL alone, though, a page that isn't in memory is read
 *   with everything around it, 4 MB on Btrfs: 50 lookups in a file of
 *   3.7 GB read 333 MB and not 0.7. So each page is asked for by itself
 *   before it is looked at, and all of a large value at once
 *   (jato_ask_for, page_get_inline). A page that is on its way already is
 *   none the kernel reads around. Unlike mdbx's own read-ahead none of
 *   this asks for the whole file. Whoever reads all rows under a prefix
 *   says so first (jato_mdbx_ask_ahead), and the large values among them
 *   are asked for all at once, not one after the other with a wait for
 *   each. */
#include "mdbx.h"
#include <stddef.h>
#include <stdint.h>

enum {
    JATO_CUR_FIRST = 0,
    JATO_CUR_NEXT = 1,
    JATO_CUR_LAST = 2,
    JATO_CUR_PREV = 3,
    JATO_CUR_SET_RANGE = 4,
    JATO_CUR_SET = 5,
};

int jato_mdbx_open(
    const char *path,
    intptr_t size_lower,
    intptr_t size_now,
    intptr_t size_upper,
    intptr_t growth_step,
    intptr_t shrink_threshold,
    uint64_t max_dbs,
    uint64_t max_readers,
    int exclusive,
    MDBX_env **out_env
) {
    MDBX_env *env = NULL;
    int rc = mdbx_env_create(&env);
    if (rc != MDBX_SUCCESS) {
        return rc;
    }
    rc = mdbx_env_set_option(env, MDBX_opt_max_db, max_dbs);
    if (rc == MDBX_SUCCESS) {
        rc = mdbx_env_set_option(env, MDBX_opt_max_readers, max_readers);
    }
    if (rc == MDBX_SUCCESS) {
        rc = mdbx_env_set_geometry(
            env,
            size_lower,
            size_now,
            size_upper,
            growth_step,
            shrink_threshold,
            -1 /* OS native page size */
        );
    }
    /* The shared StampCache schedules steady syncs under index-writer.lock.
     * MDBX_opt_sync_{bytes,period} require an active environment and would
     * introduce a second sync schedule if set after open. */
    if (rc == MDBX_SUCCESS) {
        MDBX_env_flags_t flags =
            MDBX_NOSUBDIR |
            MDBX_ACCEDE |
            MDBX_NOSTICKYTHREADS |
            MDBX_NORDAHEAD |
            MDBX_SAFE_NOSYNC;
        if (exclusive) flags |= MDBX_EXCLUSIVE;
        rc = mdbx_env_open(env, path, flags, exclusive ? 0 : 0600);
    }
    if (rc != MDBX_SUCCESS) {
        mdbx_env_close_ex(env, true);
        return rc;
    }
    int dead = 0;
    (void)mdbx_reader_check(env, &dead);
    *out_env = env;
    return MDBX_SUCCESS;
}

extern int jato_mdbx_closes_as_before;
extern void (*jato_mdbx_lingers)(void);

/* For tests: close as an earlier Jato did, which destroyed the mutexes of
 * a lock file it left in place, and kept the data file locked until it had
 * unmapped it. */
void jato_mdbx_test_close_as_before(int on) {
    jato_mdbx_closes_as_before = on;
}

/* For tests: on the next close only, pause between giving up the locks
 * and unmapping the data file. */
void jato_mdbx_test_linger(void (*pause)(void)) {
    jato_mdbx_lingers = pause;
}

/* A transaction that could not start because the mutexes in the lock file
 * are not there, or because this handle gave up after finding that out.
 * Nothing is said by either of the file itself. */
int jato_mdbx_is_unusable_handle(int rc) {
    return rc == MDBX_EINVAL || rc == MDBX_PANIC;
}

int jato_mdbx_close(MDBX_env *env) {
    if (!env) {
        return MDBX_SUCCESS;
    }
    return mdbx_env_close_ex(env, true);
}

int jato_mdbx_reader_check(MDBX_env *env, int *dead) {
    return mdbx_reader_check(env, dead);
}

int jato_mdbx_sync(MDBX_env *env) {
    return mdbx_env_sync_ex(env, true, false);
}

int jato_mdbx_txn_begin(MDBX_env *env, int read_only, MDBX_txn **out_txn) {
    MDBX_txn_flags_t flags = read_only ? MDBX_TXN_RDONLY : MDBX_TXN_READWRITE;
    return mdbx_txn_begin_ex(env, NULL, flags, out_txn, NULL);
}

int jato_mdbx_txn_commit(MDBX_txn *txn) {
    return mdbx_txn_commit_ex(txn, NULL);
}

int jato_mdbx_txn_abort(MDBX_txn *txn) {
    return mdbx_txn_abort(txn);
}

int jato_mdbx_dbi_open(MDBX_txn *txn, const char *name, int create, uint32_t *out_dbi) {
    MDBX_dbi dbi = 0;
    MDBX_db_flags_t flags = create ? MDBX_CREATE : MDBX_DB_DEFAULTS;
    int rc = mdbx_dbi_open(txn, name, flags, &dbi);
    if (rc == MDBX_SUCCESS) {
        *out_dbi = (uint32_t)dbi;
    }
    return rc;
}

int jato_mdbx_get(
    const MDBX_txn *txn,
    uint32_t dbi,
    const void *key_ptr,
    size_t key_len,
    const void **val_ptr,
    size_t *val_len
) {
    MDBX_val k;
    k.iov_base = (void *)key_ptr;
    k.iov_len = key_len;
    MDBX_val v;
    v.iov_base = NULL;
    v.iov_len = 0;
    int rc = mdbx_get(txn, (MDBX_dbi)dbi, &k, &v);
    if (rc == MDBX_SUCCESS) {
        *val_ptr = v.iov_base;
        *val_len = v.iov_len;
    }
    return rc;
}

int jato_mdbx_put(
    MDBX_txn *txn,
    uint32_t dbi,
    const void *key_ptr,
    size_t key_len,
    const void *val_ptr,
    size_t val_len,
    int no_overwrite
) {
    MDBX_val k;
    k.iov_base = (void *)key_ptr;
    k.iov_len = key_len;
    MDBX_val v;
    v.iov_base = (void *)val_ptr;
    v.iov_len = val_len;
    MDBX_put_flags_t flags = no_overwrite ? MDBX_NOOVERWRITE : MDBX_UPSERT;
    return mdbx_put(txn, (MDBX_dbi)dbi, &k, &v, flags);
}

int jato_mdbx_del(
    MDBX_txn *txn,
    uint32_t dbi,
    const void *key_ptr,
    size_t key_len
) {
    MDBX_val k;
    k.iov_base = (void *)key_ptr;
    k.iov_len = key_len;
    return mdbx_del(txn, (MDBX_dbi)dbi, &k, NULL);
}

int jato_mdbx_cursor_open(MDBX_txn *txn, uint32_t dbi, MDBX_cursor **out_cur) {
    return mdbx_cursor_open(txn, (MDBX_dbi)dbi, out_cur);
}

void jato_mdbx_cursor_close(MDBX_cursor *cur) {
    if (cur) {
        mdbx_cursor_close(cur);
    }
}

int jato_mdbx_cursor_get(
    MDBX_cursor *cur,
    int op_code,
    const void **key_ptr,
    size_t *key_len,
    const void **val_ptr,
    size_t *val_len
) {
    MDBX_cursor_op op;
    switch (op_code) {
        case JATO_CUR_FIRST: op = MDBX_FIRST; break;
        case JATO_CUR_NEXT: op = MDBX_NEXT; break;
        case JATO_CUR_LAST: op = MDBX_LAST; break;
        case JATO_CUR_PREV: op = MDBX_PREV; break;
        case JATO_CUR_SET_RANGE: op = MDBX_SET_RANGE; break;
        case JATO_CUR_SET: op = MDBX_SET; break;
        default: return MDBX_EINVAL;
    }
    MDBX_val k;
    k.iov_base = (void *)(*key_ptr);
    k.iov_len = *key_len;
    MDBX_val v;
    v.iov_base = NULL;
    v.iov_len = 0;
    int rc = mdbx_cursor_get(cur, &k, &v, op);
    if (rc == MDBX_SUCCESS) {
        *key_ptr = k.iov_base;
        *key_len = k.iov_len;
        *val_ptr = v.iov_base;
        *val_len = v.iov_len;
    }
    return rc;
}

int jato_mdbx_cursor_del(MDBX_cursor *cur) {
    return mdbx_cursor_del(cur, MDBX_UPSERT);
}

#if !(defined(JATO_MDBX_PAGES_COUNT_AS_USED) && (defined(__linux__) || defined(__gnu_linux__)))
int jato_mdbx_ask_ahead(MDBX_cursor *cur, const void *prefix, size_t len) {
    (void)cur;
    (void)prefix;
    (void)len;
    return MDBX_SUCCESS;
}
#endif

int jato_mdbx_dbi_entries(const MDBX_txn *txn, uint32_t dbi, uint64_t *out_entries) {
    MDBX_stat st;
    int rc = mdbx_dbi_stat(txn, (MDBX_dbi)dbi, &st, sizeof(st));
    if (rc == MDBX_SUCCESS) {
        *out_entries = st.ms_entries;
    }
    return rc;
}

/* The room a table takes in the file: its branch, leaf and overflow pages. */
int jato_mdbx_dbi_bytes(const MDBX_txn *txn, uint32_t dbi, uint64_t *out_bytes) {
    MDBX_stat st;
    int rc = mdbx_dbi_stat(txn, (MDBX_dbi)dbi, &st, sizeof(st));
    if (rc == MDBX_SUCCESS) {
        *out_bytes = (st.ms_branch_pages + st.ms_leaf_pages + st.ms_overflow_pages) * (uint64_t)st.ms_psize;
    }
    return rc;
}

int jato_mdbx_env_info(
    const MDBX_env *env,
    const MDBX_txn *txn,
    uint64_t *out_map_size,
    uint64_t *out_file_size,
    uint64_t *out_recent_txnid,
    uint32_t *out_readers
) {
    MDBX_envinfo info;
    int rc = mdbx_env_info_ex(env, txn, &info, sizeof(info));
    if (rc == MDBX_SUCCESS) {
        if (out_map_size) *out_map_size = info.mi_mapsize;
        if (out_file_size) *out_file_size = info.mi_geo.current;
        if (out_recent_txnid) *out_recent_txnid = info.mi_recent_txnid;
        if (out_readers) *out_readers = info.mi_numreaders;
    }
    return rc;
}

const char *jato_mdbx_strerror(int rc) {
    return mdbx_strerror(rc);
}

int jato_mdbx_is_notfound(int rc) {
    return rc == MDBX_NOTFOUND;
}

int jato_mdbx_is_keyexist(int rc) {
    return rc == MDBX_KEYEXIST;
}

int jato_mdbx_is_corrupted(int rc) {
    /* MDBX_PANIC is no part of this: it says that this process's handle
     * gave up, as it does when a mutex in the lock file cannot be taken,
     * and nothing of the file. An index put aside for it was whole. */
    return rc == MDBX_CORRUPTED || rc == MDBX_INVALID || rc == MDBX_PAGE_NOTFOUND ||
           rc == MDBX_VERSION_MISMATCH || rc == MDBX_INCOMPATIBLE;
}

int jato_mdbx_is_readers_full(int rc) {
    return rc == MDBX_READERS_FULL;
}

int jato_mdbx_is_busy(int rc) {
    return rc == MDBX_BUSY;
}
