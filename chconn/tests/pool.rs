//! Pool tests against a live server named by `CHCONN_TEST_URL`
//! (`clickhouse://default@127.0.0.1:<port>/default`). Skipped when it is unset.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chconn::codec::column::{Num, Str};
use chconn::{Config, Conn, Error, Pool, PoolOptions};

fn pool(max_size: usize, acquire_timeout: Duration) -> Option<Pool> {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return None;
    };
    let cfg = Config::from_url(&url).expect("CHCONN_TEST_URL");
    let mut opts = PoolOptions::default();
    opts.max_size = max_size;
    opts.acquire_timeout = acquire_timeout;
    Some(Pool::new(cfg, opts).unwrap())
}

/// `SELECT 7` returns 7 on a connection from `pool`.
async fn assert_select_7(pool: &Pool) {
    let mut conn = pool.get().await.unwrap();
    let mut n = Num::<u8>::new();
    let mut sel = conn.query("SELECT 7").select((&mut n,)).await.unwrap();
    assert!(sel.next().await.unwrap());
    assert_eq!(sel.columns().0.values(), &[7]);
    assert!(!sel.next().await.unwrap());
}

/// The client port of `conn`'s socket, as the server sees it: which
/// connection this is.
async fn client_port(conn: &mut Conn) -> u16 {
    let mut n = Num::<u16>::new();
    let mut sel = conn
        .query("SELECT port FROM system.processes WHERE query_id = queryID()")
        .select((&mut n,))
        .await
        .unwrap();
    assert!(sel.next().await.unwrap());
    let port = sel.columns().0.values()[0];
    while sel.next().await.unwrap() {}
    port
}

#[test]
fn pool_options_default() {
    let o = PoolOptions::default();
    assert_eq!(o.max_size, 10);
    assert_eq!(o.acquire_timeout, Duration::from_secs(30));
}

#[test]
fn pool_max_size_is_checked() {
    for max_size in [0, usize::MAX] {
        let mut opts = PoolOptions::default();
        opts.max_size = max_size;
        let e = Pool::new(Config::default(), opts).err().expect("accepted");
        assert!(
            matches!(&e, Error::Config(m) if m.contains("max_size")),
            "{e:?}"
        );
    }
}

#[tokio::test]
async fn pool_bounds_concurrency() {
    let Some(pool) = pool(2, Duration::from_secs(5)) else {
        return;
    };
    let (holding, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let ports = Mutex::new(HashSet::new());
    let hold = || async {
        let mut conn = pool.get().await.unwrap();
        let now = holding.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        let port = client_port(&mut conn).await;
        ports.lock().unwrap().insert(port);
        tokio::time::sleep(Duration::from_millis(300)).await;
        holding.fetch_sub(1, Ordering::SeqCst);
    };
    let t = Instant::now();
    tokio::join!(hold(), hold(), hold());
    assert!(
        t.elapsed() >= Duration::from_millis(600),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(peak.load(Ordering::SeqCst), 2);
    // The third get reused a returned connection.
    assert_eq!(ports.lock().unwrap().len(), 2, "connections opened");
}

#[tokio::test]
async fn pool_acquire_timeout() {
    let Some(pool) = pool(1, Duration::from_millis(100)) else {
        return;
    };
    let held = pool.get().await.unwrap();
    let t = Instant::now();
    let e = pool
        .get()
        .await
        .err()
        .expect("a second get while one is held");
    assert!(
        matches!(&e, Error::Timeout { what: "pool acquire", after } if *after == Duration::from_millis(100)),
        "{e:?}"
    );
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    drop(held);
    assert_select_7(&pool).await;
}

/// A write cancelled mid-block poisons the connection; dropped, it is
/// discarded and the next `get` opens a new one.
#[tokio::test]
async fn poisoned_conn_is_replaced() {
    let Some(pool) = pool(1, Duration::from_secs(5)) else {
        return;
    };
    let mut conn = pool.get().await.unwrap();
    let port = client_port(&mut conn).await;
    conn.exec("DROP TABLE IF EXISTS chconn_test_pool_poison")
        .await
        .unwrap();
    conn.exec("CREATE TABLE chconn_test_pool_poison (s String) ENGINE = Null")
        .await
        .unwrap();
    // 64 MiB: more than the socket buffers take in one poll.
    let mut s = Str::new();
    for _ in 0..1_000_000 {
        s.push(&[b'x'; 64]);
    }
    let mut ins = conn
        .query("INSERT INTO chconn_test_pool_poison")
        .insert()
        .await
        .unwrap();
    let cols = (&mut s,);
    {
        let mut write = std::pin::pin!(ins.write(&cols));
        let polled =
            std::future::poll_fn(|cx| std::task::Poll::Ready(write.as_mut().poll(cx))).await;
        assert!(polled.is_pending(), "the block was sent in one poll");
    }
    drop(ins);
    assert!(conn.is_broken());
    drop(conn);
    let mut conn = pool.get().await.unwrap();
    assert!(!conn.is_broken());
    assert_ne!(
        client_port(&mut conn).await,
        port,
        "the broken connection came back"
    );
    conn.exec("DROP TABLE chconn_test_pool_poison")
        .await
        .unwrap();
}

/// A query that times out mid-stream leaves its connection draining; back
/// in the pool, it is settled by the next `get` and reused.
#[tokio::test]
async fn timed_out_query_then_pool_reuse() {
    let Some(pool) = pool(1, Duration::from_secs(5)) else {
        return;
    };
    let port = {
        let mut conn = pool.get().await.unwrap();
        let port = client_port(&mut conn).await;
        let mut n = Num::<u8>::new();
        let mut sel = conn
            .query("SELECT sleepEachRow(0.1) FROM numbers(50)")
            .setting("max_block_size", 1)
            .timeout(Duration::from_millis(400))
            .select((&mut n,))
            .await
            .unwrap();
        let mut blocks = 0;
        let e = loop {
            match sel.next().await {
                Ok(true) => blocks += 1,
                Ok(false) => panic!("the query ended within its timeout"),
                Err(e) => break e,
            }
        };
        assert!(blocks > 0, "timed out before any block");
        assert!(matches!(&e, Error::Timeout { what: "query", .. }), "{e:?}");
        drop(sel);
        assert!(!conn.is_broken());
        port
    };
    assert_select_7(&pool).await;
    let mut conn = pool.get().await.unwrap();
    let now = client_port(&mut conn).await;
    let url = std::env::var("CHCONN_TEST_URL").unwrap();
    if Config::from_url(&url).unwrap().http {
        assert_ne!(now, port, "HTTP closes the connection of such a query");
    } else {
        assert_eq!(now, port, "a new connection was opened");
    }
}
