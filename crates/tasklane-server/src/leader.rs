//! Leadership for the work that must run in one process only: the ticket-source sync, pull-request
//! feedback, hourly housekeeping and the chat bridge (docs/design/08-restart-and-disk.md, part A).
//!
//! The leader is whoever holds a Postgres advisory lock (`pg_try_advisory_lock`) on its own connection.
//! The lock belongs to that session: when the process exits or the connection dies, Postgres releases it,
//! so a crash never leaves a stale flag behind. Everyone else keeps trying every few seconds and takes
//! over when the lock is free. Job claiming and the reaper do not need this; they are safe in parallel.

use std::time::Duration;

use sqlx::{Connection, PgConnection};
use tokio::sync::watch;

/// The advisory-lock key of the singleton loops ("tasklane" as eight bytes).
pub const LEADER_KEY: i64 = 0x7461_736b_6c61_6e65;

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// How often a process that is not the leader tries for the lock again.
    pub retry: Duration,
    /// How often the leader checks that its connection (and so its lock) is alive.
    pub ping: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            retry: Duration::from_secs(3),
            ping: Duration::from_secs(5),
        }
    }
}

/// Whether this process is the leader right now. Cheap to clone and to ask.
#[derive(Clone)]
pub struct Leadership {
    rx: watch::Receiver<bool>,
}

impl Leadership {
    /// A leadership that is always held, for a process that is the only one by construction (tests).
    pub fn always() -> Leadership {
        let (tx, rx) = watch::channel(true);
        // keep the sender alive for the life of the program: a dropped sender would still leave `true` readable
        std::mem::forget(tx);
        Leadership { rx }
    }

    pub fn is_leader(&self) -> bool {
        *self.rx.borrow()
    }

    /// Wait until this process is the leader. False if `stop` fired first.
    pub async fn wait_leader(&mut self, stop: &mut watch::Receiver<bool>) -> bool {
        loop {
            if *stop.borrow() {
                return false;
            }
            if *self.rx.borrow_and_update() {
                return true;
            }
            tokio::select! {
                r = self.rx.changed() => if r.is_err() { return false },
                r = stop.changed() => if r.is_err() { return false },
            }
        }
    }

    /// Wait until leadership is lost (or `stop` fires).
    pub async fn wait_lost(&mut self, stop: &mut watch::Receiver<bool>) {
        loop {
            if *stop.borrow() || !*self.rx.borrow_and_update() {
                return;
            }
            tokio::select! {
                r = self.rx.changed() => if r.is_err() { return },
                r = stop.changed() => if r.is_err() { return },
            }
        }
    }

    /// Start contending for the lock on a connection of its own (not from the pool, so a busy pool
    /// can never starve it and a pool recycle never drops it). The task ends when `stop` fires,
    /// releasing the lock first so the next process takes over at once.
    pub fn spawn(
        database_url: String,
        key: i64,
        timing: Timing,
        mut stop: watch::Receiver<bool>,
    ) -> (Leadership, tokio::task::JoinHandle<()>) {
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            loop {
                if *stop.borrow() {
                    break;
                }
                let conn = tokio::time::timeout(
                    Duration::from_secs(10),
                    PgConnection::connect(&database_url),
                )
                .await;
                let mut conn = match conn {
                    Ok(Ok(c)) => c,
                    other => {
                        if let Ok(Err(e)) = other {
                            eprintln!("leader: cannot connect: {e}");
                        }
                        if wait(timing.retry, &mut stop).await {
                            break;
                        }
                        continue;
                    }
                };
                if !contend(&mut conn, key, timing, &tx, &mut stop).await {
                    break;
                }
                tx.send_replace(false);
                let _ = conn.close().await;
            }
            tx.send_replace(false);
        });
        (Leadership { rx }, task)
    }
}

/// True if the caller should go on (the connection died), false if `stop` fired.
async fn contend(
    conn: &mut PgConnection,
    key: i64,
    timing: Timing,
    tx: &watch::Sender<bool>,
    stop: &mut watch::Receiver<bool>,
) -> bool {
    let mut leader = false;
    loop {
        let step = if leader { timing.ping } else { timing.retry };
        // a probe that hangs counts as a dead connection
        let probe = tokio::time::timeout(Duration::from_secs(10), async {
            if leader {
                sqlx::query_scalar::<_, i32>("SELECT 1")
                    .fetch_one(&mut *conn)
                    .await
                    .map(|_| true)
            } else {
                sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
                    .bind(key)
                    .fetch_one(&mut *conn)
                    .await
            }
        })
        .await
        .unwrap_or(Err(sqlx::Error::PoolTimedOut));
        match probe {
            Ok(true) if !leader => {
                leader = true;
                eprintln!("leader: this process now runs the singleton loops");
                tx.send_replace(true);
            }
            Ok(_) => {}
            Err(e) => {
                if leader {
                    eprintln!("leader: connection lost ({e}); stepping down");
                }
                return true;
            }
        }
        if wait(step, stop).await {
            if leader {
                tx.send_replace(false);
                let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
                    .bind(key)
                    .execute(&mut *conn)
                    .await;
                let _ = conn.ping().await;
            }
            return false;
        }
    }
}

/// Sleep for `d`; true if `stop` fired first.
async fn wait(d: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    if *stop.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(d) => false,
        _ = stop.changed() => true,
    }
}
