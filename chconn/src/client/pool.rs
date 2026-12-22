use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::config::Config;
use super::conn::{Conn, Connector};
use crate::error::{Error, Result};

/// Options for a [`Pool`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PoolOptions {
    /// At most this many connections are open (in use or idle) at once.
    pub max_size: usize,
    /// How long [`Pool::get`] waits for a connection to come free. It bounds
    /// only that wait: settling each idle connection is bounded by
    /// [`Config::drain_timeout`], and opening a new one by
    /// [`Config::connect_timeout`].
    pub acquire_timeout: Duration,
}

/// 10 connections and a 30 s acquire timeout.
impl Default for PoolOptions {
    fn default() -> Self {
        PoolOptions {
            max_size: 10,
            acquire_timeout: Duration::from_secs(30),
        }
    }
}

/// A bounded pool of connections to one server. Cloning it is cheap and
/// shares the pool.
///
/// [`get`](Pool::get) hands out a [`PooledConn`]; dropping it returns the
/// connection to the pool, unless it is broken ([`Conn::is_broken`]), in
/// which case it is closed. A connection returned in the middle of a query
/// (a cursor or insert dropped unfinished, a query that timed out) is
/// cancelled and drained by the next `get` that takes it, within
/// [`Config::drain_timeout`]; if that fails it is closed and the next idle
/// connection, or a new one, is used instead.
///
/// Idle connections get no liveness check: one the server closed while it
/// sat idle fails its first query, and that query is not retried.
///
/// The pool spawns no background tasks: all work happens in `get` and drop.
#[derive(Clone)]
pub struct Pool {
    inner: Arc<Inner>,
}

struct Inner {
    cfg: Config,
    /// Built once for every connect.
    connector: Connector,
    acquire_timeout: Duration,
    permits: Arc<Semaphore>,
    /// Last in, first out. Never held across an await.
    idle: Mutex<Vec<Conn>>,
}

impl Inner {
    fn pop_idle(&self) -> Option<Conn> {
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
    }
}

impl Pool {
    /// A pool connecting with `cfg`. Nothing is opened until the first `get`.
    /// A bad TLS config, or a `max_size` of 0 or above
    /// [`Semaphore::MAX_PERMITS`], is [`Error::Config`].
    pub fn new(cfg: Config, opts: PoolOptions) -> Result<Pool> {
        if !(1..=Semaphore::MAX_PERMITS).contains(&opts.max_size) {
            return Err(Error::Config(format!(
                "pool max_size must be 1 to {}, got {}",
                Semaphore::MAX_PERMITS,
                opts.max_size
            )));
        }
        Ok(Pool {
            inner: Arc::new(Inner {
                connector: Connector::new(&cfg).map_err(Error::Config)?,
                cfg,
                acquire_timeout: opts.acquire_timeout,
                permits: Arc::new(Semaphore::new(opts.max_size)),
                idle: Mutex::new(Vec::new()),
            }),
        })
    }

    /// A connection: the most recently returned idle one, settled, or a new
    /// one. Waits at most `acquire_timeout` for one to come free, else
    /// returns [`Error::Timeout`] with `what` `"pool acquire"`. An error
    /// opening a new connection is returned as is.
    pub async fn get(&self) -> Result<PooledConn> {
        let after = self.inner.acquire_timeout;
        let acquire = self.inner.permits.clone().acquire_owned();
        // The semaphore is never closed: the only error is the timeout.
        let Ok(Ok(permit)) = tokio::time::timeout(after, acquire).await else {
            return Err(Error::Timeout {
                what: "pool acquire",
                after,
            });
        };
        while let Some(mut conn) = self.inner.pop_idle() {
            // Fails only by poisoning it; then it is dropped, closing it.
            if conn.settle().await.is_ok() {
                return Ok(self.pooled(conn, permit));
            }
        }
        let conn = Conn::connect_with(&self.inner.cfg, &self.inner.connector).await?;
        Ok(self.pooled(conn, permit))
    }

    fn pooled(&self, conn: Conn, permit: OwnedSemaphorePermit) -> PooledConn {
        PooledConn {
            conn: Some(conn),
            pool: self.inner.clone(),
            _permit: permit,
        }
    }
}

/// A connection from a [`Pool`]; it derefs to [`Conn`]. Dropping it returns
/// the connection to the pool, or closes it if it is broken;
/// [`discard`](PooledConn::discard) closes it either way.
pub struct PooledConn {
    /// `None` only during drop.
    conn: Option<Conn>,
    pool: Arc<Inner>,
    /// Released after `drop` has put the connection back.
    _permit: OwnedSemaphorePermit,
}

impl PooledConn {
    /// Closes the connection instead of returning it to the pool, and frees
    /// its place in the pool. Use it when the connection carries state the
    /// next user must not see, such as settings set with `SET` or temporary
    /// tables.
    pub fn discard(mut self) {
        self.conn = None;
    }
}

impl Deref for PooledConn {
    type Target = Conn;
    fn deref(&self) -> &Conn {
        self.conn.as_ref().expect("present until drop")
    }
}

impl DerefMut for PooledConn {
    fn deref_mut(&mut self) -> &mut Conn {
        self.conn.as_mut().expect("present until drop")
    }
}

impl Drop for PooledConn {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take()
            && !conn.is_broken()
        {
            self.pool
                .idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(conn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::conn::ConnState;

    fn idle(p: &Pool) -> usize {
        p.inner.idle.lock().unwrap().len()
    }

    /// Dropping a broken connection closes it; a healthy one goes back idle.
    #[tokio::test]
    async fn drop_discards_only_broken() {
        let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
            eprintln!("skipping: CHCONN_TEST_URL not set");
            return;
        };
        let pool = Pool::new(Config::from_url(&url).unwrap(), PoolOptions::default()).unwrap();
        let conn = pool.get().await.unwrap();
        drop(conn);
        assert_eq!(idle(&pool), 1);
        let mut conn = pool.get().await.unwrap();
        assert_eq!(idle(&pool), 0);
        conn.state = ConnState::Poisoned;
        drop(conn);
        assert_eq!(idle(&pool), 0);
    }

    /// A discarded connection is closed, not returned, and frees its permit.
    #[tokio::test]
    async fn discard_closes_and_frees_the_permit() {
        let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
            eprintln!("skipping: CHCONN_TEST_URL not set");
            return;
        };
        let opts = PoolOptions {
            max_size: 1,
            acquire_timeout: Duration::from_secs(1),
        };
        let pool = Pool::new(Config::from_url(&url).unwrap(), opts).unwrap();
        drop(pool.get().await.unwrap());
        assert_eq!(idle(&pool), 1);
        let conn = pool.get().await.unwrap();
        assert_eq!(idle(&pool), 0);
        conn.discard();
        assert_eq!(idle(&pool), 0);
        assert_eq!(pool.inner.permits.available_permits(), 1);
        // The pool's one slot is free again: a new connection is opened.
        let conn = pool.get().await.unwrap();
        assert!(!conn.is_broken());
    }
}
