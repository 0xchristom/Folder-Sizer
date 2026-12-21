use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::ptr::{null, null_mut};

const OK: c_int = 0;
const ROW: c_int = 100;
const DONE: c_int = 101;
const READ_ONLY: c_int = 0x01;
const READ_WRITE_CREATE: c_int = 0x02 | 0x04;
const FULL_MUTEX: c_int = 0x0001_0000;

type Db = c_void;
type Stmt = c_void;
type Callback = unsafe extern "C" fn(*mut c_void) -> c_int;

#[link(name = "winsqlite3", kind = "raw-dylib")]
extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        db: *mut *mut Db,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut Db) -> c_int;
    fn sqlite3_errmsg(db: *mut Db) -> *const c_char;
    fn sqlite3_busy_timeout(db: *mut Db, milliseconds: c_int) -> c_int;
    fn sqlite3_progress_handler(
        db: *mut Db,
        instructions: c_int,
        callback: Option<Callback>,
        user_data: *mut c_void,
    );
    fn sqlite3_exec(
        db: *mut Db,
        sql: *const c_char,
        callback: Option<
            unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int,
        >,
        user_data: *mut c_void,
        error: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut Db,
        sql: *const c_char,
        length: c_int,
        stmt: *mut *mut Stmt,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_finalize(stmt: *mut Stmt) -> c_int;
    fn sqlite3_reset(stmt: *mut Stmt) -> c_int;
    fn sqlite3_clear_bindings(stmt: *mut Stmt) -> c_int;
    fn sqlite3_bind_blob(
        stmt: *mut Stmt,
        index: c_int,
        value: *const c_void,
        length: c_int,
        destroy: *const c_void,
    ) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut Stmt, index: c_int, value: i64) -> c_int;
    fn sqlite3_step(stmt: *mut Stmt) -> c_int;
    fn sqlite3_column_int64(stmt: *mut Stmt, index: c_int) -> i64;
    fn sqlite3_column_blob(stmt: *mut Stmt, index: c_int) -> *const c_void;
    fn sqlite3_column_bytes(stmt: *mut Stmt, index: c_int) -> c_int;
}

pub(crate) struct Connection(*mut Db);

// SQLite is opened in serialized mode. Moving an idle connection to another
// thread is safe. Rust keeps it !Sync, and statements borrow the connection.
unsafe impl Send for Connection {}

impl Connection {
    pub(crate) fn open(path: &Path, write: bool) -> Result<Self, String> {
        let filename = path
            .to_str()
            .and_then(|path| CString::new(path).ok())
            .ok_or("The database path must be valid Unicode without NUL characters")?;
        let mut db = null_mut();
        let flags = if write { READ_WRITE_CREATE } else { READ_ONLY } | FULL_MUTEX;
        let status = unsafe { sqlite3_open_v2(filename.as_ptr(), &mut db, flags, null()) };
        if db.is_null() {
            return Err(format!(
                "Opening the SizeShelf database failed (SQLite {status})"
            ));
        }
        let connection = Self(db);
        connection.check(status)?;
        let milliseconds = if write { 100 } else { 20 };
        connection.check(unsafe { sqlite3_busy_timeout(db, milliseconds) })?;
        Ok(connection)
    }

    fn error(&self, status: c_int) -> String {
        let message = unsafe { CStr::from_ptr(sqlite3_errmsg(self.0)) }.to_string_lossy();
        format!("SizeShelf database: {message} (SQLite {status})")
    }

    fn check(&self, status: c_int) -> Result<(), String> {
        if status == OK {
            Ok(())
        } else {
            Err(self.error(status))
        }
    }

    pub(crate) fn execute(&self, sql: &str) -> Result<(), String> {
        let sql = CString::new(sql).expect("SQL contains no NUL");
        self.check(unsafe { sqlite3_exec(self.0, sql.as_ptr(), None, null_mut(), null_mut()) })
    }

    pub(crate) fn prepare(&self, sql: &str) -> Result<Statement<'_>, String> {
        let length = c_int::try_from(sql.len()).expect("fixed SQL length fits in a C integer");
        let mut statement = null_mut();
        self.check(unsafe {
            sqlite3_prepare_v2(
                self.0,
                sql.as_ptr().cast(),
                length,
                &mut statement,
                null_mut(),
            )
        })?;
        Ok(Statement {
            connection: self,
            raw: statement,
        })
    }

    pub(crate) fn integer(&self, sql: &str) -> Result<i64, String> {
        let mut statement = self.prepare(sql)?;
        if statement.next()? {
            Ok(statement.column(0))
        } else {
            Err("SizeShelf database returned no value".into())
        }
    }

    pub(crate) fn transaction(&self) -> Result<Transaction<'_>, String> {
        self.begin("BEGIN IMMEDIATE")
    }

    pub(crate) fn read_transaction(&self) -> Result<Transaction<'_>, String> {
        self.begin("BEGIN")
    }

    fn begin(&self, sql: &str) -> Result<Transaction<'_>, String> {
        self.execute(sql)?;
        Ok(Transaction {
            connection: self,
            committed: false,
        })
    }

    pub(crate) fn cancel_on<'a>(
        &'a self,
        cancel: &'a std::sync::atomic::AtomicBool,
    ) -> Progress<'a> {
        unsafe extern "C" fn check_cancel(data: *mut c_void) -> c_int {
            use std::sync::atomic::{AtomicBool, Ordering};
            unsafe { &*data.cast::<AtomicBool>() }.load(Ordering::Relaxed) as c_int
        }
        unsafe {
            sqlite3_progress_handler(
                self.0,
                4_096,
                Some(check_cancel),
                std::ptr::from_ref(cancel).cast_mut().cast(),
            );
        }
        Progress(self)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe { sqlite3_close(self.0) };
    }
}

pub(crate) struct Progress<'a>(&'a Connection);

impl Drop for Progress<'_> {
    fn drop(&mut self) {
        unsafe { sqlite3_progress_handler(self.0 .0, 0, None, null_mut()) };
    }
}

pub(crate) struct Transaction<'a> {
    connection: &'a Connection,
    committed: bool,
}

impl Transaction<'_> {
    pub(crate) fn commit(mut self) -> Result<(), String> {
        self.connection.execute("COMMIT")?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.connection.execute("ROLLBACK");
        }
    }
}

pub(crate) struct Statement<'a> {
    connection: &'a Connection,
    raw: *mut Stmt,
}

impl Statement<'_> {
    pub(crate) fn bind_blob(&mut self, index: c_int, bytes: &[u8]) -> Result<(), String> {
        let length = c_int::try_from(bytes.len()).map_err(|_| "SQLite value is too large")?;
        // SQLITE_TRANSIENT requests a copy before the borrowed slice can expire.
        let transient = usize::MAX as *const c_void;
        self.connection.check(unsafe {
            sqlite3_bind_blob(self.raw, index, bytes.as_ptr().cast(), length, transient)
        })
    }

    pub(crate) fn bind(&mut self, index: c_int, value: i64) -> Result<(), String> {
        self.connection
            .check(unsafe { sqlite3_bind_int64(self.raw, index, value) })
    }

    pub(crate) fn next(&mut self) -> Result<bool, String> {
        match unsafe { sqlite3_step(self.raw) } {
            ROW => Ok(true),
            DONE => Ok(false),
            status => Err(self.connection.error(status)),
        }
    }

    pub(crate) fn column(&self, index: c_int) -> i64 {
        unsafe { sqlite3_column_int64(self.raw, index) }
    }

    pub(crate) fn blob<const N: usize>(&self, index: c_int) -> Result<[u8; N], String> {
        let blob = unsafe { sqlite3_column_blob(self.raw, index) };
        let length = unsafe { sqlite3_column_bytes(self.raw, index) };
        if blob.is_null() || length as usize != N {
            return Err("Invalid file identity in the SizeShelf database".into());
        }
        Ok(unsafe { blob.cast::<[u8; N]>().read() })
    }

    pub(crate) fn bytes(&self, index: c_int) -> &[u8] {
        let blob = unsafe { sqlite3_column_blob(self.raw, index) };
        let length = unsafe { sqlite3_column_bytes(self.raw, index) };
        if blob.is_null() || length <= 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(blob.cast(), length as usize) }
        }
    }

    pub(crate) fn reset(&mut self) -> Result<(), String> {
        self.connection.check(unsafe { sqlite3_reset(self.raw) })?;
        self.connection
            .check(unsafe { sqlite3_clear_bindings(self.raw) })
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        unsafe { sqlite3_finalize(self.raw) };
    }
}
