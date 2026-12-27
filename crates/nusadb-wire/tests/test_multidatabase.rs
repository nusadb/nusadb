//! Multiple databases over the wire (physical model): a connection is routed to its
//! startup database's engine, `CREATE`/`DROP DATABASE` act on the cluster, databases are isolated,
//! and an unknown database is refused at startup.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration test: unwrap/panic-on-failure is the assertion mechanism"
)]
#![allow(
    clippy::significant_drop_tightening,
    reason = "the mock cluster holds its lock across the read-then-mutate of one operation, mirroring \
              the real DatabaseManager's atomic catalog updates"
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nusadb_btree::BtreeEngine;
use nusadb_core::{IsolationLevel, StorageEngine};
use nusadb_wire::{
    BackendMessage, ClusterError, Connection, DatabaseCluster, FrontendMessage, PROTOCOL_VERSION,
    Requester, ServerConfig, serve_cluster_with_shutdown,
};
use tokio::net::{TcpListener, TcpStream};

/// An in-memory multiple-database cluster mirroring `DatabaseManager`'s semantics (one engine per
/// database, isolation, the same create/drop guards) without touching the filesystem.
struct MockCluster {
    engines: Mutex<HashMap<String, Arc<dyn StorageEngine>>>,
    /// The recorded owner of each database created through the wire.
    owners: Mutex<HashMap<String, String>>,
    /// Each database `CREATE DATABASE` made, with its owner and the owner of `public` it was
    /// asked to record.
    public_owners: Mutex<Vec<(String, String, Option<String>)>>,
    /// Why a role that is not a superuser may not connect, when only superusers may.
    superusers_only: Option<String>,
}

impl MockCluster {
    fn new() -> Self {
        let mut engines: HashMap<String, Arc<dyn StorageEngine>> = HashMap::new();
        engines.insert("nusadb".to_owned(), Arc::new(BtreeEngine::new()));
        Self {
            engines: Mutex::new(engines),
            owners: Mutex::new(HashMap::new()),
            public_owners: Mutex::new(Vec::new()),
            superusers_only: None,
        }
    }
}

impl DatabaseCluster for MockCluster {
    fn open(&self, name: &str) -> Result<Option<Arc<dyn StorageEngine>>, ClusterError> {
        Ok(self.engines.lock().unwrap().get(name).cloned())
    }

    fn create(&self, name: &str, if_not_exists: bool, owner: &str) -> Result<bool, ClusterError> {
        let mut engines = self.engines.lock().unwrap();
        if engines.contains_key(name) {
            return if if_not_exists {
                Ok(false)
            } else {
                Err(ClusterError::AlreadyExists(name.to_owned()))
            };
        }
        engines.insert(name.to_owned(), Arc::new(BtreeEngine::new()));
        self.owners
            .lock()
            .unwrap()
            .insert(name.to_owned(), owner.to_owned());
        Ok(true)
    }

    fn create_owned(
        &self,
        name: &str,
        if_not_exists: bool,
        owner: &str,
        public_owner: Option<&str>,
    ) -> Result<bool, ClusterError> {
        let created = self.create(name, if_not_exists, owner)?;
        if created {
            self.public_owners.lock().unwrap().push((
                name.to_owned(),
                owner.to_owned(),
                public_owner.map(str::to_owned),
            ));
        }
        Ok(created)
    }

    fn drop_database(
        &self,
        name: &str,
        if_exists: bool,
        connected: &str,
        requester: &Requester,
    ) -> Result<bool, ClusterError> {
        let mut engines = self.engines.lock().unwrap();
        if !engines.contains_key(name) {
            return if if_exists {
                Ok(false)
            } else {
                Err(ClusterError::NotFound(name.to_owned()))
            };
        }
        let owner = self.owners.lock().unwrap().get(name).cloned();
        requester.may_alter(name, owner.as_deref())?;
        if name == connected {
            return Err(ClusterError::InUse(name.to_owned()));
        }
        if name == "nusadb" {
            return Err(ClusterError::Unsupported(
                "cannot drop the default database".to_owned(),
            ));
        }
        engines.remove(name);
        self.owners.lock().unwrap().remove(name);
        Ok(true)
    }

    fn owner(&self, name: &str) -> Result<Option<String>, ClusterError> {
        if !self.engines.lock().unwrap().contains_key(name) {
            return Err(ClusterError::NotFound(name.to_owned()));
        }
        Ok(self.owners.lock().unwrap().get(name).cloned())
    }

    fn set_owner(
        &self,
        name: &str,
        new_owner: &str,
        requester: &Requester,
    ) -> Result<(), ClusterError> {
        let owner = self.owner(name)?;
        requester.may_give(name, owner.as_deref(), new_owner)?;
        self.owners
            .lock()
            .unwrap()
            .insert(name.to_owned(), new_owner.to_owned());
        Ok(())
    }

    fn list_owners(&self) -> Vec<(String, Option<String>)> {
        let owners = self.owners.lock().unwrap();
        self.list()
            .into_iter()
            .map(|name| {
                let owner = owners.get(&name).cloned();
                (name, owner)
            })
            .collect()
    }

    fn list(&self) -> Vec<String> {
        let mut names: Vec<String> = self.engines.lock().unwrap().keys().cloned().collect();
        names.sort();
        names
    }

    fn superusers_only(&self) -> Option<String> {
        self.superusers_only.clone()
    }
}

/// The outcome of a simple query, distilled from the backend message stream.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// A non-row statement completed with this command tag.
    Done(String),
    /// `n` data rows were returned.
    Rows(usize),
    /// The statement errored with this SQLSTATE.
    Error(String),
}

/// Open a connection and complete the startup handshake for `database`. Returns the connection, or
/// the `(code, _)` of the fatal error if the database does not exist.
async fn connect(
    addr: std::net::SocketAddr,
    database: &str,
) -> Result<Connection<TcpStream>, String> {
    connect_as(addr, database, "u").await
}

/// Connect as a named user. Most tests do not care and use [`connect`]; the ones that exercise
/// statements reserved to a superuser (policy DDL) need the bootstrap role.
async fn connect_as(
    addr: std::net::SocketAddr,
    database: &str,
    user: &str,
) -> Result<Connection<TcpStream>, String> {
    let mut client = Connection::new(TcpStream::connect(addr).await.unwrap());
    client
        .write_frame(
            &FrontendMessage::Startup {
                major: PROTOCOL_VERSION.0,
                minor: PROTOCOL_VERSION.1,
                user: user.to_owned(),
                database: database.to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    loop {
        let Some(frame) = client.read_frame().await.unwrap() else {
            return Err("closed".to_owned());
        };
        match BackendMessage::decode(&frame).unwrap() {
            BackendMessage::ReadyForQuery(_) => return Ok(client),
            BackendMessage::Error { code, .. } => return Err(code),
            _ => {},
        }
    }
}

/// Run a simple query and distil its outcome (rows / command tag / error).
async fn run(client: &mut Connection<TcpStream>, sql: &str) -> Outcome {
    client
        .write_frame(
            &FrontendMessage::Query {
                sql: sql.to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    read_outcome(client).await
}

/// Run `sql` over the extended protocol (parse, bind, execute, sync) and distil its outcome as
/// [`run`] does.
async fn run_extended(client: &mut Connection<TcpStream>, sql: &str) -> Outcome {
    for message in [
        FrontendMessage::Parse {
            name: String::new(),
            sql: sql.to_owned(),
            param_types: Vec::new(),
        },
        FrontendMessage::Bind {
            portal: String::new(),
            statement: String::new(),
            params: Vec::new(),
            result_formats: Vec::new(),
        },
        FrontendMessage::Execute {
            portal: String::new(),
            max_rows: 0,
        },
        FrontendMessage::Sync,
    ] {
        client
            .write_frame(&message.encode().unwrap())
            .await
            .unwrap();
    }
    read_outcome(client).await
}

/// Read the replies up to `ReadyForQuery`: the rows, command tag or error they carry.
async fn read_outcome(client: &mut Connection<TcpStream>) -> Outcome {
    let mut rows = 0;
    let mut tag = None;
    let mut err = None;
    loop {
        let frame = client
            .read_frame()
            .await
            .unwrap()
            .expect("server closed mid-query");
        match BackendMessage::decode(&frame).unwrap() {
            BackendMessage::DataRow { .. } => rows += 1,
            BackendMessage::CommandComplete { tag: t } => tag = Some(t),
            BackendMessage::Error { code, .. } => err = Some(code),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    err.map_or_else(
        || {
            if rows > 0 {
                Outcome::Rows(rows)
            } else {
                Outcome::Done(tag.unwrap_or_default())
            }
        },
        Outcome::Error,
    )
}

/// Run a simple query and return only its `CommandComplete` tag, regardless of whether the
/// statement also streamed rows (which [`run`] collapses to `Outcome::Rows`). Panics on error.
async fn tag_of(client: &mut Connection<TcpStream>, sql: &str) -> String {
    client
        .write_frame(
            &FrontendMessage::Query {
                sql: sql.to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    let mut tag = None;
    loop {
        let frame = client
            .read_frame()
            .await
            .unwrap()
            .expect("server closed mid-query");
        match BackendMessage::decode(&frame).unwrap() {
            BackendMessage::CommandComplete { tag: t } => tag = Some(t),
            BackendMessage::Error { code, .. } => panic!("query `{sql}` errored: {code}"),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    tag.unwrap_or_default()
}

/// Run a query and return its first row's first column as text (for `SELECT current_database()`).
async fn scalar(client: &mut Connection<TcpStream>, sql: &str) -> String {
    client
        .write_frame(
            &FrontendMessage::Query {
                sql: sql.to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    let mut value = None;
    loop {
        let frame = client
            .read_frame()
            .await
            .unwrap()
            .expect("server closed mid-query");
        match BackendMessage::decode(&frame).unwrap() {
            BackendMessage::DataRow { values } if value.is_none() => {
                value = values
                    .into_iter()
                    .next()
                    .flatten()
                    .map(|b| String::from_utf8_lossy(&b).into_owned());
            },
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    value.expect("a scalar value")
}

/// Run a query and return the first column of every row, in order (for the `nusadb_databases`
/// catalog listing).
async fn column_values(client: &mut Connection<TcpStream>, sql: &str) -> Vec<String> {
    client
        .write_frame(
            &FrontendMessage::Query {
                sql: sql.to_owned(),
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    let mut out = Vec::new();
    loop {
        let frame = client
            .read_frame()
            .await
            .unwrap()
            .expect("server closed mid-query");
        match BackendMessage::decode(&frame).unwrap() {
            BackendMessage::DataRow { values } => out.push(
                values
                    .into_iter()
                    .next()
                    .flatten()
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default(),
            ),
            BackendMessage::ReadyForQuery(_) => break,
            _ => {},
        }
    }
    out
}

#[tokio::test]
async fn multiple_databases_create_isolate_and_drop_over_the_wire() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    // Connecting to the bootstrap default works; CREATE DATABASE registers a new one.
    let mut def = connect_as(addr, "nusadb", "nusadb-root")
        .await
        .expect("connect default");
    assert_eq!(
        run(&mut def, "CREATE DATABASE shop").await,
        Outcome::Done("CREATE DATABASE".to_owned())
    );
    assert!(cluster.list().contains(&"shop".to_owned()));
    // A duplicate without IF NOT EXISTS is the duplicate-database code; with it, a no-op.
    assert_eq!(
        run(&mut def, "CREATE DATABASE shop").await,
        Outcome::Error("42P04".to_owned())
    );
    assert_eq!(
        run(&mut def, "CREATE DATABASE IF NOT EXISTS shop").await,
        Outcome::Done("CREATE DATABASE".to_owned())
    );

    // A second connection to `shop` writes a table there.
    let mut shop = connect(addr, "shop").await.expect("connect shop");
    assert_eq!(
        run(&mut shop, "CREATE TABLE t (id INT NOT NULL)").await,
        Outcome::Done("CREATE TABLE".to_owned())
    );
    assert_eq!(
        run(&mut shop, "INSERT INTO t VALUES (7)").await,
        Outcome::Done("INSERT 1".to_owned())
    );
    assert_eq!(run(&mut shop, "SELECT id FROM t").await, Outcome::Rows(1));

    // The default database is isolated: it has no `t` (separate engine).
    assert!(matches!(
        run(&mut def, "SELECT id FROM t").await,
        Outcome::Error(_)
    ));

    // CURRENT_DATABASE() names the database each connection is bound to.
    assert_eq!(scalar(&mut shop, "SELECT current_database()").await, "shop");
    assert_eq!(
        scalar(&mut def, "SELECT current_database()").await,
        "nusadb"
    );
    // Every `*_catalog` column of `information_schema` holds the database too.
    for sql in [
        "SELECT DISTINCT table_catalog FROM information_schema.tables",
        "SELECT DISTINCT table_catalog FROM information_schema.columns",
        "SELECT DISTINCT udt_catalog FROM information_schema.columns",
        "SELECT DISTINCT catalog_name FROM information_schema.schemata",
    ] {
        assert_eq!(scalar(&mut shop, sql).await, "shop", "{sql}");
    }

    // Connecting to a database that does not exist is refused at startup (3D000).
    assert_eq!(connect(addr, "ghost").await.unwrap_err(), "3D000");

    // DROP DATABASE removes it; dropping the database the connection is in is refused (55006).
    assert_eq!(
        run(&mut def, "DROP DATABASE nusadb").await,
        Outcome::Error("55006".to_owned())
    );
    // `shop` still has a live connection, but the in-memory cluster does not track that, so the drop
    // succeeds here — the point under test is the wire routing of the command, not the refcount guard
    // (covered by the DatabaseManager unit tests).
    drop(shop);
    assert_eq!(
        run(&mut def, "DROP DATABASE shop").await,
        Outcome::Done("DROP DATABASE".to_owned())
    );
    assert!(!cluster.list().contains(&"shop".to_owned()));

    server.abort();
}

/// `CREATE DATABASE` asks the cluster to record the role that runs it (the role a `SET ROLE`
/// switched to, when one did) as the owner of the new database and of its `public` schema, and no
/// owner of `public` for the bootstrap superuser. A role that may not create databases records
/// nothing.
#[tokio::test]
async fn create_database_names_the_creator_that_may_create_databases() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mock = Arc::new(MockCluster::new());
    let cluster: Arc<dyn DatabaseCluster> = mock.clone();
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        cluster,
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));
    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in [
        "CREATE ROLE dave LOGIN CREATEDB",
        "CREATE ROLE sam LOGIN SUPERUSER",
        "CREATE ROLE pat LOGIN",
    ] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }
    for (user, database, allowed) in [
        ("dave", "by_dave", true),
        ("sam", "by_sam", true),
        ("pat", "by_pat", false),
        ("nobody", "by_nobody", false),
        ("nusadb-root", "by_root", true),
    ] {
        let mut conn = connect_as(addr, "nusadb", user).await.unwrap();
        let expected = if allowed {
            Outcome::Done("CREATE DATABASE".to_owned())
        } else {
            Outcome::Error("42501".to_owned())
        };
        assert_eq!(
            run(&mut conn, &format!("CREATE DATABASE {database}")).await,
            expected,
            "{user}"
        );
    }
    assert!(matches!(
        run(&mut root, "SET ROLE dave").await,
        Outcome::Done(_)
    ));
    assert!(matches!(
        run(&mut root, "CREATE DATABASE as_dave").await,
        Outcome::Done(_)
    ));
    // Nothing is recorded for a database that already exists.
    let mut dave = connect_as(addr, "nusadb", "dave").await.unwrap();
    assert!(matches!(
        run(&mut dave, "CREATE DATABASE IF NOT EXISTS by_root").await,
        Outcome::Done(_)
    ));
    let made = |database: &str, owner: &str, public_owner: Option<&str>| {
        (
            database.to_owned(),
            owner.to_owned(),
            public_owner.map(str::to_owned),
        )
    };
    assert_eq!(
        *mock.public_owners.lock().unwrap(),
        vec![
            made("by_dave", "dave", Some("dave")),
            made("by_sam", "sam", Some("sam")),
            made("by_root", "nusadb-root", None),
            made("as_dave", "dave", Some("dave")),
        ]
    );
    server.abort();
}

#[tokio::test]
async fn nusadb_databases_catalog_lists_the_cluster() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    let mut def = connect_as(addr, "nusadb", "nusadb-root")
        .await
        .expect("connect default");
    // `SHOW` reads only a configuration parameter, so `SHOW DATABASES` — a non-standard listing
    // statement, not a parameter — is rejected loudly (unrecognized-parameter error), while
    // `SHOW <config-param>` still works.
    assert!(
        matches!(run(&mut def, "SHOW DATABASES").await, Outcome::Error(code) if code == "42704"),
        "SHOW DATABASES must be rejected as an unknown parameter",
    );
    assert!(
        matches!(run(&mut def, "show databases").await, Outcome::Error(_)),
        "the rejection is case-insensitive",
    );
    // A real config parameter is untouched (`SHOW` still reads GUCs).
    assert!(matches!(
        run(&mut def, "SHOW search_path").await,
        Outcome::Rows(_)
    ));

    // The supported replacement: `SELECT name FROM nusadb_databases` lists the cluster via the
    // engine's own `nusadb_*` system catalog. Initially only the bootstrap default.
    assert_eq!(
        column_values(&mut def, "SELECT name FROM nusadb_databases").await,
        vec!["nusadb".to_owned()]
    );

    // Newly created databases appear; the relation supports real SQL — projection, ORDER BY, WHERE.
    run(&mut def, "CREATE DATABASE shop").await;
    run(&mut def, "CREATE DATABASE analytics").await;
    assert_eq!(
        column_values(&mut def, "SELECT name FROM nusadb_databases ORDER BY name").await,
        vec![
            "analytics".to_owned(),
            "nusadb".to_owned(),
            "shop".to_owned(),
        ]
    );
    assert_eq!(
        column_values(
            &mut def,
            "SELECT * FROM nusadb_databases WHERE name = 'shop'"
        )
        .await,
        vec!["shop".to_owned()]
    );

    server.abort();
}

#[tokio::test]
async fn database_ops_are_refused_inside_a_transaction_block() {
    // CREATE/DROP DATABASE are non-transactional: they must be refused inside an open transaction
    // block — both an active one and an aborted-but-still-open (`Failed`) one — never silently run
    // (an irreversible physical drop from a doomed transaction would be data loss).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    let mut c = connect_as(addr, "nusadb", "nusadb-root")
        .await
        .expect("connect");
    assert_eq!(
        run(&mut c, "CREATE DATABASE keepme").await,
        Outcome::Done("CREATE DATABASE".to_owned())
    );

    // Active transaction block: DROP DATABASE is refused (25001) and `keepme` survives.
    assert_eq!(
        run(&mut c, "BEGIN").await,
        Outcome::Done("BEGIN".to_owned())
    );
    assert_eq!(
        run(&mut c, "DROP DATABASE keepme").await,
        Outcome::Error("25001".to_owned())
    );
    assert_eq!(
        run(&mut c, "ROLLBACK").await,
        Outcome::Done("ROLLBACK".to_owned())
    );
    assert!(cluster.list().contains(&"keepme".to_owned()));

    // Aborted (Failed) transaction block: a prior error doomed the transaction, so DROP DATABASE is
    // refused like any statement there (25P02), not executed (the bug this guards against missed
    // the `Failed` state).
    assert_eq!(
        run(&mut c, "BEGIN").await,
        Outcome::Done("BEGIN".to_owned())
    );
    assert!(matches!(
        run(&mut c, "SELECT * FROM no_such_table").await,
        Outcome::Error(_)
    ));
    assert_eq!(
        run(&mut c, "DROP DATABASE keepme").await,
        Outcome::Error("25P02".to_owned())
    );
    assert!(
        cluster.list().contains(&"keepme".to_owned()),
        "the database must survive a drop attempted from an aborted transaction"
    );
    assert_eq!(
        run(&mut c, "ROLLBACK").await,
        Outcome::Done("ROLLBACK".to_owned())
    );

    // In auto-commit the same DROP succeeds.
    assert_eq!(
        run(&mut c, "DROP DATABASE keepme").await,
        Outcome::Done("DROP DATABASE".to_owned())
    );
    assert!(!cluster.list().contains(&"keepme".to_owned()));

    server.abort();
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one cluster walked through each role and statement in order"
)]
async fn database_statements_need_the_owner_or_the_attribute_they_name() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));
    let err = |code: &str| Outcome::Error(code.to_owned());
    let done = |tag: &str| Outcome::Done(tag.to_owned());

    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in [
        "CREATE ROLE alice LOGIN CREATEDB",
        "CREATE ROLE plain LOGIN",
        "CREATE ROLE team CREATEDB",
        "GRANT alice TO plain",
        "GRANT team TO plain",
        "CREATE DATABASE rootdb",
    ] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }

    // A role with CREATEDB creates a database and owns it; the catalog says so.
    let mut alice = connect_as(addr, "nusadb", "alice").await.unwrap();
    assert_eq!(
        run(&mut alice, "CREATE DATABASE adb").await,
        done("CREATE DATABASE")
    );
    assert_eq!(
        scalar(
            &mut root,
            "SELECT owner FROM nusadb_databases WHERE name = 'adb'"
        )
        .await,
        "alice"
    );

    // Neither a role without CREATEDB, nor a login with no role, nor a member of a role that has
    // it creates one; a member of the owner does not own it.
    for user in ["plain", "nobody"] {
        let mut c = connect_as(addr, "nusadb", user).await.unwrap();
        assert_eq!(
            run(&mut c, "CREATE DATABASE theirs").await,
            err("42501"),
            "{user}"
        );
        assert_eq!(
            run(&mut c, "CREATE DATABASE IF NOT EXISTS adb").await,
            err("42501")
        );
        for sql in [
            "DROP DATABASE adb",
            "DROP DATABASE IF EXISTS adb",
            "DROP DATABASE rootdb",
            "ALTER DATABASE adb RENAME TO stolen",
            "ALTER DATABASE adb OWNER TO plain",
            "ALTER DATABASE adb SET work_mem = '64kB'",
            "ALTER DATABASE adb RESET ALL",
        ] {
            assert_eq!(run(&mut c, sql).await, err("42501"), "{user}: {sql}");
        }
        // A missing database answers as missing, as it does for anyone.
        assert_eq!(run(&mut c, "DROP DATABASE ghost").await, err("3D000"));
        assert_eq!(
            run(&mut c, "DROP DATABASE IF EXISTS ghost").await,
            done("DROP DATABASE")
        );
        assert_eq!(
            run(&mut c, "ALTER DATABASE ghost SET x = 1").await,
            err("3D000")
        );
    }
    assert!(cluster.list().contains(&"adb".to_owned()));

    // A role acting through SET ROLE uses that role's attributes, and owns nothing by it.
    let mut plain = connect_as(addr, "nusadb", "plain").await.unwrap();
    assert_eq!(run(&mut plain, "SET ROLE alice").await, done("SET"));
    assert_eq!(run(&mut plain, "DROP DATABASE adb").await, err("42501"));
    assert_eq!(run(&mut plain, "SET ROLE team").await, done("SET"));
    assert_eq!(
        run(&mut plain, "CREATE DATABASE tdb").await,
        done("CREATE DATABASE")
    );
    assert_eq!(
        scalar(
            &mut root,
            "SELECT owner FROM nusadb_databases WHERE name = 'tdb'"
        )
        .await,
        "team"
    );
    // A superuser login acting as a plain role through SET ROLE is that role for a database
    // statement, and a superuser again after RESET ROLE.
    assert_eq!(run(&mut root, "SET ROLE plain").await, done("SET"));
    for sql in [
        "CREATE DATABASE pdb",
        "DROP DATABASE adb",
        "ALTER DATABASE adb OWNER TO plain",
        "ALTER DATABASE adb SET x = 1",
    ] {
        assert_eq!(run(&mut root, sql).await, err("42501"), "{sql}");
    }
    assert!(matches!(
        run(&mut root, "RESET ROLE").await,
        Outcome::Done(_)
    ));

    // The owner alters and renames its own database (both accepted, neither changes anything
    // else), may not give it away, and drops it. A database of another role stays out of reach.
    for sql in [
        "ALTER DATABASE adb SET work_mem = '64kB'",
        "ALTER DATABASE adb RENAME TO adb2",
        "ALTER DATABASE adb OWNER TO alice",
        "ALTER DATABASE adb OWNER TO CURRENT_USER",
    ] {
        assert_eq!(run(&mut alice, sql).await, done("ALTER DATABASE"), "{sql}");
    }
    assert_eq!(
        run(&mut alice, "ALTER DATABASE adb OWNER TO plain").await,
        err("42501")
    );
    assert_eq!(
        run(&mut alice, "ALTER DATABASE adb OWNER TO ghost").await,
        err("42704")
    );
    assert_eq!(run(&mut alice, "DROP DATABASE rootdb").await, err("42501"));
    assert_eq!(
        run(&mut alice, "ALTER DATABASE rootdb SET x = 1").await,
        err("42501")
    );
    // Inside a block a refusal fails the block; OWNER TO is not run there at all.
    assert_eq!(run(&mut alice, "BEGIN").await, done("BEGIN"));
    assert_eq!(
        run(&mut alice, "ALTER DATABASE adb SET x = 1").await,
        done("ALTER DATABASE")
    );
    assert_eq!(
        run(&mut alice, "ALTER DATABASE adb OWNER TO alice").await,
        err("25001")
    );
    assert_eq!(
        run(&mut alice, "ALTER DATABASE adb SET x = 1").await,
        err("25P02")
    );
    assert_eq!(run(&mut alice, "ROLLBACK").await, done("ROLLBACK"));
    assert_eq!(run(&mut alice, "BEGIN").await, done("BEGIN"));
    assert_eq!(
        run(&mut alice, "ALTER DATABASE rootdb SET x = 1").await,
        err("42501")
    );
    assert_eq!(run(&mut alice, "SELECT 1").await, err("25P02"));
    assert_eq!(run(&mut alice, "ROLLBACK").await, done("ROLLBACK"));
    assert_eq!(
        run(&mut alice, "DROP DATABASE adb").await,
        done("DROP DATABASE")
    );

    // Without CREATEDB an owner may still drop its database but not rename it.
    assert_eq!(
        run(&mut root, "CREATE DATABASE given").await,
        done("CREATE DATABASE")
    );
    assert_eq!(
        run(&mut root, "ALTER DATABASE given OWNER TO plain").await,
        done("ALTER DATABASE")
    );
    let mut plain = connect_as(addr, "nusadb", "plain").await.unwrap();
    assert_eq!(
        run(&mut plain, "ALTER DATABASE given RENAME TO g2").await,
        err("42501")
    );
    assert_eq!(
        run(&mut plain, "ALTER DATABASE given SET x = 1").await,
        done("ALTER DATABASE")
    );
    assert_eq!(
        run(&mut plain, "DROP DATABASE given").await,
        done("DROP DATABASE")
    );

    // A superuser acts on every database, and gives one to an existing role only.
    assert_eq!(
        run(&mut root, "ALTER DATABASE rootdb OWNER TO ghost").await,
        err("42704")
    );
    assert_eq!(
        run(&mut root, "DROP DATABASE tdb").await,
        done("DROP DATABASE")
    );
    assert_eq!(
        run(&mut root, "DROP DATABASE rootdb").await,
        done("DROP DATABASE")
    );

    server.abort();
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one cluster walked through each way to reach a superuser role in order"
)]
async fn only_a_superuser_hands_out_a_superuser_role() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));
    let err = |code: &str| Outcome::Error(code.to_owned());
    let done = |tag: &str| Outcome::Done(tag.to_owned());

    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in [
        "CREATE ROLE cr LOGIN CREATEROLE",
        "CREATE ROLE zed LOGIN CREATEDB",
        "CREATE ROLE boss SUPERUSER",
        "CREATE ROLE viaroot",
        "GRANT \"nusadb-root\" TO viaroot",
        "CREATE ROLE viaboss",
        "GRANT boss TO viaboss",
        "CREATE ROLE held LOGIN",
        "GRANT \"nusadb-root\" TO held",
        "CREATE ROLE ordinary",
        "CREATE ROLE plain LOGIN",
        // Chains of three hops into each kind of superuser role, and NOINHERIT links into one.
        "CREATE ROLE c3",
        "GRANT boss TO c3",
        "CREATE ROLE c2",
        "GRANT c3 TO c2",
        "CREATE ROLE c1",
        "GRANT c2 TO c1",
        "CREATE ROLE r3",
        "GRANT \"nusadb-root\" TO r3",
        "CREATE ROLE r2",
        "GRANT r3 TO r2",
        "CREATE ROLE r1",
        "GRANT r2 TO r1",
        "CREATE ROLE n2 NOINHERIT",
        "GRANT boss TO n2",
        "CREATE ROLE n1 NOINHERIT",
        "GRANT n2 TO n1",
    ] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }
    let mut zed = connect_as(addr, "nusadb", "zed").await.unwrap();
    assert_eq!(
        run(&mut zed, "CREATE DATABASE zdb").await,
        done("CREATE DATABASE")
    );

    // A CREATEROLE role administers ordinary roles, but neither grants, revokes nor otherwise
    // administers the bootstrap superuser, a SUPERUSER role, or a role that belongs to either, and
    // does not become a superuser by any other road.
    let mut cr = connect_as(addr, "nusadb", "cr").await.unwrap();
    for sql in [
        "GRANT \"nusadb-root\" TO cr",
        "GRANT \"nusadb-root\" TO cr WITH ADMIN OPTION",
        "GRANT \"nusadb-root\" TO ordinary",
        "CREATE ROLE h1 IN ROLE \"nusadb-root\"",
        "CREATE ROLE h2 IN GROUP \"nusadb-root\"",
        "GRANT boss TO cr",
        "GRANT viaroot TO cr",
        "GRANT viaboss TO cr",
        "CREATE ROLE h3 IN ROLE viaroot",
        "CREATE ROLE h4 IN ROLE viaboss",
        "REVOKE \"nusadb-root\" FROM held",
        "REVOKE viaroot FROM cr",
        "ALTER ROLE viaroot NOLOGIN",
        "ALTER ROLE viaboss NOLOGIN",
        "ALTER ROLE boss NOLOGIN",
        "DROP ROLE viaroot",
        "ALTER ROLE cr SUPERUSER",
        "CREATE ROLE s1 SUPERUSER",
        "SET ROLE \"nusadb-root\"",
        "SET ROLE boss",
        "DROP DATABASE zdb",
        "ALTER DATABASE zdb OWNER TO cr",
        // However many hops lie between, and whether or not a link inherits.
        "GRANT c1 TO cr",
        "GRANT r1 TO cr",
        "GRANT n1 TO cr",
        "GRANT n2 TO cr",
        "CREATE ROLE h6 IN ROLE c1",
        "CREATE ROLE h7 IN ROLE n1",
        "REVOKE c2 FROM c1",
        "ALTER ROLE c1 NOLOGIN",
        "ALTER ROLE r1 NOLOGIN",
        "DROP ROLE n1",
    ] {
        assert_eq!(run(&mut cr, sql).await, err("42501"), "{sql}");
    }
    for sql in [
        "CREATE ROLE \"NUSADB-ROOT\"",
        "ALTER ROLE \"nusadb-root\" NOSUPERUSER",
        "DROP ROLE \"nusadb-root\"",
        "SET SESSION AUTHORIZATION \"nusadb-root\"",
    ] {
        assert!(
            matches!(run(&mut cr, sql).await, Outcome::Error(_)),
            "{sql}"
        );
    }
    for sql in [
        "GRANT ordinary TO cr",
        "REVOKE ordinary FROM cr",
        "CREATE ROLE h5 IN ROLE ordinary",
    ] {
        assert!(matches!(run(&mut cr, sql).await, Outcome::Done(_)), "{sql}");
    }
    assert_eq!(
        scalar(
            &mut root,
            "SELECT count(*) FROM nusadb_role_members WHERE role IN ('nusadb-root', 'boss', \
             'viaroot', 'viaboss', 'c1', 'r1', 'n1', 'n2') AND member NOT IN ('viaroot', 'viaboss', \
             'held', 'c3', 'r3', 'n2', 'n1')"
        )
        .await,
        "0"
    );

    // A membership in the bootstrap superuser lends nothing until the member switches to it, and
    // the member may not pass it on; once a superuser revokes it, the switch is refused too.
    let mut held = connect_as(addr, "nusadb", "held").await.unwrap();
    assert_eq!(run(&mut held, "DROP DATABASE zdb").await, err("42501"));
    assert_eq!(
        run(&mut held, "GRANT \"nusadb-root\" TO plain").await,
        err("42501")
    );
    assert_eq!(
        run(&mut root, "REVOKE \"nusadb-root\" FROM held").await,
        done("REVOKE")
    );
    let mut held = connect_as(addr, "nusadb", "held").await.unwrap();
    assert_eq!(
        run(&mut held, "SET ROLE \"nusadb-root\"").await,
        err("42501")
    );
    assert_eq!(run(&mut held, "DROP DATABASE zdb").await, err("42501"));

    server.abort();
}

/// Open a block at `level` and read, so that the block holds a snapshot from now on.
async fn begin_reading(client: &mut Connection<TcpStream>, level: &str) {
    assert_eq!(
        run(client, &format!("BEGIN ISOLATION LEVEL {level}")).await,
        Outcome::Done("BEGIN".to_owned())
    );
    assert!(matches!(
        run(client, "SELECT count(*) FROM nusadb_databases").await,
        Outcome::Rows(_)
    ));
}

/// Each of `sqls` is refused with 42501 inside the open block, each under its own savepoint so the
/// block goes on.
async fn refused_in_block(client: &mut Connection<TcpStream>, sqls: &[&str], level: &str) {
    for sql in sqls {
        assert!(matches!(run(client, "SAVEPOINT s").await, Outcome::Done(_)));
        assert_eq!(
            run(client, sql).await,
            Outcome::Error("42501".to_owned()),
            "{level}: {sql}"
        );
        assert!(matches!(
            run(client, "ROLLBACK TO SAVEPOINT s").await,
            Outcome::Done(_)
        ));
    }
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "each promotion and demotion walked through at each isolation level in order"
)]
async fn role_checks_see_the_roles_as_last_committed_at_every_isolation_level() {
    let err = |code: &str| Outcome::Error(code.to_owned());
    let done = |tag: &str| Outcome::Done(tag.to_owned());
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
        let server = tokio::spawn(serve_cluster_with_shutdown(
            listener,
            Arc::clone(&cluster),
            ServerConfig::default(),
            std::future::pending::<()>(),
        ));
        let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        for sql in [
            "CREATE ROLE cr LOGIN CREATEROLE",
            "CREATE ROLE zed LOGIN CREATEDB",
            "CREATE ROLE boss SUPERUSER",
            "CREATE ROLE plain LOGIN",
            "CREATE ROLE p1",
            "CREATE ROLE p2",
            "CREATE ROLE p3",
            "CREATE ROLE p4",
            "GRANT p4 TO plain",
            "CREATE ROLE xs SUPERUSER",
            "CREATE ROLE xc CREATEROLE",
            "CREATE ROLE xd CREATEDB",
            "CREATE ROLE dm LOGIN",
            "GRANT xs TO dm",
            "GRANT xc TO dm",
            "GRANT xd TO dm",
            "CREATE ROLE ys SUPERUSER",
            "CREATE ROLE di LOGIN",
            "GRANT ys TO di",
        ] {
            assert!(
                matches!(run(&mut root, sql).await, Outcome::Done(_)),
                "{sql}"
            );
        }
        let mut zed = connect_as(addr, "nusadb", "zed").await.unwrap();
        assert_eq!(
            run(&mut zed, "CREATE DATABASE zdb").await,
            done("CREATE DATABASE")
        );

        // Roles a superuser turns into superuser roles while a CREATEROLE role's block is open are
        // superuser roles to that block at once.
        let mut cr = connect_as(addr, "nusadb", "cr").await.unwrap();
        begin_reading(&mut cr, level).await;
        for sql in [
            "ALTER ROLE p1 SUPERUSER",
            "GRANT boss TO p2",
            "GRANT \"nusadb-root\" TO p3",
            "GRANT boss TO p4",
        ] {
            assert!(
                matches!(run(&mut root, sql).await, Outcome::Done(_)),
                "{sql}"
            );
        }
        refused_in_block(
            &mut cr,
            &[
                "GRANT p1 TO cr",
                "GRANT p2 TO cr",
                "GRANT p3 TO cr",
                "CREATE ROLE h1 IN ROLE p1",
                "REVOKE p4 FROM plain",
                "ALTER ROLE p2 CREATEDB",
                "DROP ROLE p3",
            ],
            level,
        )
        .await;
        assert_eq!(
            run_extended(&mut cr, "GRANT p1 TO cr").await,
            err("42501"),
            "{level}"
        );
        assert_eq!(run(&mut cr, "ROLLBACK").await, done("ROLLBACK"));
        for sql in [
            "SET ROLE p1",
            "SET ROLE boss",
            "SET ROLE \"nusadb-root\"",
            "DROP DATABASE zdb",
        ] {
            assert_eq!(run(&mut cr, sql).await, err("42501"), "{level}: {sql}");
        }

        // A role a superuser demotes while a block acting as it is open loses the attribute in
        // that block at once, and so does a member whose membership is revoked.
        let mut dm = connect_as(addr, "nusadb", "dm").await.unwrap();
        for (role, demote, sqls) in [
            (
                "xs",
                "ALTER ROLE xs NOSUPERUSER",
                &[
                    "CREATE ROLE s1 SUPERUSER",
                    "GRANT boss TO plain",
                    "CHECKPOINT",
                ][..],
            ),
            ("xc", "ALTER ROLE xc NOCREATEROLE", &["CREATE ROLE h2"][..]),
            ("xd", "ALTER ROLE xd NOCREATEDB", &["CREATE SCHEMA sx"][..]),
        ] {
            assert_eq!(run(&mut dm, &format!("SET ROLE {role}")).await, done("SET"));
            begin_reading(&mut dm, level).await;
            assert!(matches!(run(&mut root, demote).await, Outcome::Done(_)));
            refused_in_block(&mut dm, sqls, level).await;
            assert_eq!(run(&mut dm, "ROLLBACK").await, done("ROLLBACK"));
        }
        assert_eq!(run(&mut dm, "SET ROLE xs").await, done("SET"));
        for sql in ["DROP DATABASE zdb", "CHECKPOINT"] {
            assert_eq!(run(&mut dm, sql).await, err("42501"), "{level}: {sql}");
        }
        assert_eq!(run(&mut dm, "SET ROLE xd").await, done("SET"));
        assert_eq!(
            run(&mut dm, "CREATE DATABASE zdb2").await,
            err("42501"),
            "{level}"
        );
        let mut di = connect_as(addr, "nusadb", "di").await.unwrap();
        begin_reading(&mut di, level).await;
        assert_eq!(run(&mut root, "REVOKE ys FROM di").await, done("REVOKE"));
        refused_in_block(
            &mut di,
            &["CREATE ROLE s2 SUPERUSER", "GRANT boss TO plain"],
            level,
        )
        .await;
        assert_eq!(run(&mut di, "ROLLBACK").await, done("ROLLBACK"));

        assert_eq!(
            scalar(
                &mut root,
                "SELECT count(*) FROM nusadb_role_members WHERE member IN ('cr', 'plain', 'h1')"
            )
            .await,
            "1"
        );
        assert_eq!(
            scalar(
                &mut root,
                "SELECT count(*) FROM nusadb_databases WHERE name = 'zdb'"
            )
            .await,
            "1"
        );
        server.abort();
    }
}

#[tokio::test]
async fn role_statements_in_a_block_act_on_the_roles_as_last_committed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));
    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    let mut other = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in [
        "CREATE ROLE base",
        "CREATE ROLE other",
        "CREATE ROLE third",
        "CREATE ROLE gone",
    ] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }
    // What another session commits while the block is open, what the block then runs, and how it
    // is answered.
    for (meanwhile, statement, answer) in [
        ("CREATE ROLE q", "CREATE ROLE q", "42710"),
        ("ALTER ROLE base LOGIN", "ALTER ROLE base CREATEDB", ""),
        (
            "GRANT other TO base",
            "GRANT other TO base WITH ADMIN OPTION",
            "",
        ),
        ("GRANT third TO q", "DROP ROLE third", ""),
        ("DROP ROLE gone", "GRANT gone TO base", "42704"),
    ] {
        begin_reading(&mut root, "REPEATABLE READ").await;
        assert!(
            matches!(run(&mut other, meanwhile).await, Outcome::Done(_)),
            "{meanwhile}"
        );
        let outcome = run(&mut root, statement).await;
        let end = if answer.is_empty() {
            assert!(
                matches!(outcome, Outcome::Done(_)),
                "{statement}: {outcome:?}"
            );
            "COMMIT"
        } else {
            assert_eq!(outcome, Outcome::Error(answer.to_owned()), "{statement}");
            "ROLLBACK"
        };
        assert_eq!(run(&mut root, end).await, Outcome::Done(end.to_owned()));
    }
    // One row per role and per membership, none left for a dropped role, and both attributes kept.
    for (sql, want) in [
        ("SELECT count(*) FROM nusadb_roles WHERE name = 'q'", "1"),
        (
            "SELECT count(*) FROM nusadb_roles WHERE name = 'base' AND login AND createdb",
            "1",
        ),
        (
            "SELECT count(*) FROM nusadb_role_members WHERE role = 'other' AND member = 'base' AND \
             admin",
            "1",
        ),
        (
            "SELECT count(*) FROM nusadb_role_members WHERE role IN ('other', 'third', 'gone')",
            "1",
        ),
        (
            "SELECT count(*) FROM nusadb_roles WHERE name = 'third'",
            "0",
        ),
    ] {
        assert_eq!(scalar(&mut root, sql).await, want, "{sql}");
    }
    server.abort();
}

/// Memberships naming a role or a member that the role catalog does not hold.
const DANGLING_MEMBERSHIPS: &str = "SELECT count(*) FROM nusadb_role_members WHERE role NOT IN \
                                    (SELECT name FROM nusadb_roles) OR member NOT IN (SELECT name \
                                    FROM nusadb_roles)";

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "every way to add a membership raced with a drop of either side, in both orders, at \
              each isolation level"
)]
async fn a_membership_never_outlives_a_role_dropped_while_it_is_added() {
    let err = |code: &str| Outcome::Error(code.to_owned());
    let done = |tag: &str| Outcome::Done(tag.to_owned());
    // The role statements create `dba` and `fl` fresh each round; the membership statement and
    // the drop it races.
    let races = [
        ("GRANT dba TO cr", "DROP ROLE dba"),
        ("GRANT dba TO cr WITH ADMIN OPTION", "DROP ROLE dba"),
        ("CREATE ROLE h IN ROLE dba", "DROP ROLE dba"),
        ("GRANT s4 TO fl", "DROP ROLE fl"),
    ];
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
        let server = tokio::spawn(serve_cluster_with_shutdown(
            listener,
            Arc::clone(&cluster),
            ServerConfig::default(),
            std::future::pending::<()>(),
        ));
        let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        for sql in [
            "CREATE ROLE cr LOGIN CREATEROLE",
            "CREATE ROLE zed LOGIN CREATEDB",
            "CREATE ROLE s4",
        ] {
            assert!(
                matches!(run(&mut root, sql).await, Outcome::Done(_)),
                "{sql}"
            );
        }
        let mut zed = connect_as(addr, "nusadb", "zed").await.unwrap();
        assert_eq!(
            run(&mut zed, "CREATE DATABASE zdb").await,
            done("CREATE DATABASE")
        );
        let mut a = connect_as(addr, "nusadb", "cr").await.unwrap();
        let mut b = connect_as(addr, "nusadb", "cr").await.unwrap();
        for (add, drop) in races {
            // Which statement runs first, and whether the block that goes on commits before or
            // after the refused one ends.
            for (drop_first, survivor_ends_first) in
                [(true, true), (true, false), (false, true), (false, false)]
            {
                let context = format!("{level}: {add} / {drop}, drop first {drop_first}");
                for sql in ["CREATE ROLE dba", "CREATE ROLE fl LOGIN"] {
                    assert_eq!(run(&mut a, sql).await, done("CREATE ROLE"), "{context}");
                }
                begin_reading(&mut a, level).await;
                begin_reading(&mut b, level).await;
                let (first, second) = if drop_first { (drop, add) } else { (add, drop) };
                let first_done = run(&mut a, first).await;
                assert!(matches!(first_done, Outcome::Done(_)), "{context}");
                assert_eq!(run(&mut b, second).await, err("40001"), "{context}");
                if survivor_ends_first {
                    assert_eq!(run(&mut a, "COMMIT").await, done("COMMIT"), "{context}");
                    assert_eq!(run(&mut b, "ROLLBACK").await, done("ROLLBACK"), "{context}");
                } else {
                    assert_eq!(run(&mut b, "ROLLBACK").await, done("ROLLBACK"), "{context}");
                    assert_eq!(run(&mut a, "COMMIT").await, done("COMMIT"), "{context}");
                }
                assert_eq!(
                    scalar(&mut root, DANGLING_MEMBERSHIPS).await,
                    "0",
                    "{context}"
                );
                // A role made later under a dropped name is a new role with no members.
                for sql in [
                    "CREATE ROLE IF NOT EXISTS dba SUPERUSER",
                    "CREATE ROLE IF NOT EXISTS fl LOGIN",
                ] {
                    assert!(
                        matches!(run(&mut root, sql).await, Outcome::Done(_)),
                        "{context}: {sql}"
                    );
                }
                if drop_first {
                    assert_eq!(
                        scalar(
                            &mut root,
                            "SELECT count(*) FROM nusadb_role_members WHERE role = 'dba' OR \
                             member IN ('fl', 'h')"
                        )
                        .await,
                        "0",
                        "{context}"
                    );
                    for sql in ["SET ROLE dba", "DROP DATABASE zdb", "CHECKPOINT"] {
                        assert_eq!(run(&mut a, sql).await, err("42501"), "{context}: {sql}");
                    }
                }
                for sql in ["DROP ROLE IF EXISTS h", "DROP ROLE dba", "DROP ROLE fl"] {
                    assert!(
                        matches!(run(&mut root, sql).await, Outcome::Done(_)),
                        "{context}: {sql}"
                    );
                }
            }
        }
        // A membership statement whose block began before the drop committed finds the role
        // gone, and a role named in IN ROLE must exist.
        assert_eq!(run(&mut a, "CREATE ROLE dba").await, done("CREATE ROLE"));
        begin_reading(&mut b, level).await;
        assert_eq!(run(&mut a, "DROP ROLE dba").await, done("DROP ROLE"));
        assert_eq!(
            run(&mut b, "GRANT dba TO cr").await,
            err("42704"),
            "{level}"
        );
        assert_eq!(run(&mut b, "ROLLBACK").await, done("ROLLBACK"));
        assert_eq!(
            run(&mut a, "CREATE ROLE h IN ROLE ghost").await,
            err("42704"),
            "{level}"
        );
        assert_eq!(
            scalar(&mut root, DANGLING_MEMBERSHIPS).await,
            "0",
            "{level}"
        );
        // Two blocks creating the same role: the second is refused, so it is created once.
        begin_reading(&mut a, level).await;
        begin_reading(&mut b, level).await;
        assert_eq!(run(&mut a, "CREATE ROLE twin").await, done("CREATE ROLE"));
        assert_eq!(
            run(&mut b, "CREATE ROLE twin").await,
            err("40001"),
            "{level}"
        );
        assert_eq!(run(&mut b, "ROLLBACK").await, done("ROLLBACK"));
        assert_eq!(run(&mut a, "COMMIT").await, done("COMMIT"));
        assert_eq!(
            scalar(
                &mut root,
                "SELECT count(*) FROM nusadb_roles WHERE name = 'twin'"
            )
            .await,
            "1",
            "{level}"
        );
        assert_eq!(run(&mut root, "DROP ROLE twin").await, done("DROP ROLE"));
        server.abort();
    }
}

#[tokio::test]
async fn a_new_role_takes_no_membership_left_under_its_name() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));
    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in [
        "CREATE ROLE cr LOGIN CREATEROLE",
        "CREATE ROLE s4 SUPERUSER",
    ] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }
    // Rows naming roles that do not exist, as an earlier release could leave them.
    let engine = cluster.open("nusadb").unwrap().unwrap();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    for (role, member) in [("dba", "cr"), ("s4", "fl"), ("dba", "other")] {
        nusadb_sql::rbac::insert_membership(&*engine, txn, role, member, false).unwrap();
    }
    engine.commit(txn).unwrap();
    assert_eq!(scalar(&mut root, DANGLING_MEMBERSHIPS).await, "3");

    for sql in ["CREATE ROLE dba SUPERUSER", "CREATE ROLE fl LOGIN"] {
        assert_eq!(
            run(&mut root, sql).await,
            Outcome::Done("CREATE ROLE".to_owned()),
            "{sql}"
        );
    }
    assert_eq!(
        scalar(
            &mut root,
            "SELECT count(*) FROM nusadb_role_members WHERE role = 'dba' OR member = 'fl'"
        )
        .await,
        "0"
    );
    let mut cr = connect_as(addr, "nusadb", "cr").await.unwrap();
    assert_eq!(
        run(&mut cr, "SET ROLE dba").await,
        Outcome::Error("42501".to_owned())
    );
    let mut fl = connect_as(addr, "nusadb", "fl").await.unwrap();
    assert_eq!(
        run(&mut fl, "SET ROLE s4").await,
        Outcome::Error("42501".to_owned())
    );
    server.abort();
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one cluster walked through each refusal in order"
)]
async fn a_role_that_owns_a_database_is_not_dropped_while_it_does() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));
    let err = |code: &str| Outcome::Error(code.to_owned());
    let done = |tag: &str| Outcome::Done(tag.to_owned());

    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in [
        "CREATE ROLE cr LOGIN CREATEROLE",
        "CREATE ROLE zed LOGIN CREATEDB",
        "CREATE ROLE ordinary",
        "CREATE ROLE plain LOGIN",
    ] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }
    let mut zed = connect_as(addr, "nusadb", "zed").await.unwrap();
    assert_eq!(
        run(&mut zed, "CREATE DATABASE zdb").await,
        done("CREATE DATABASE")
    );
    let mut cr = connect_as(addr, "nusadb", "cr").await.unwrap();

    // A role that owns a database is not dropped while it does, also by IF EXISTS, in a list,
    // and inside a block (which the refusal fails); a role the session may not drop, or one
    // missing here, is answered as before.
    let mut plain = connect_as(addr, "nusadb", "plain").await.unwrap();
    assert_eq!(run(&mut plain, "DROP ROLE zed").await, err("42501"));
    assert_eq!(run(&mut cr, "DROP ROLE zed").await, err("2BP01"));
    // A superuser acting as another role is answered as that role.
    for (role, code) in [("plain", "42501"), ("cr", "2BP01")] {
        assert_eq!(
            run(&mut root, &format!("SET ROLE {role}")).await,
            done("SET")
        );
        assert_eq!(run(&mut root, "DROP ROLE zed").await, err(code), "{role}");
        assert_eq!(run(&mut root, "RESET ROLE").await, done("SET"));
    }
    for sql in [
        "DROP ROLE zed",
        "DROP ROLE IF EXISTS zed",
        "DROP ROLE ordinary, zed",
    ] {
        assert_eq!(run(&mut root, sql).await, err("2BP01"), "{sql}");
    }
    assert_eq!(run(&mut root, "DROP ROLE ghost").await, err("42704"));
    assert_eq!(
        run(&mut root, "DROP ROLE IF EXISTS ghost").await,
        done("DROP ROLE")
    );
    assert_eq!(run(&mut root, "BEGIN").await, done("BEGIN"));
    assert_eq!(run(&mut root, "DROP ROLE zed").await, err("2BP01"));
    assert_eq!(run(&mut root, "SELECT 1").await, err("25P02"));
    assert_eq!(run(&mut root, "ROLLBACK").await, done("ROLLBACK"));
    assert_eq!(
        scalar(
            &mut root,
            "SELECT count(*) FROM nusadb_roles WHERE name IN ('zed', 'ordinary')"
        )
        .await,
        "2"
    );
    // Given to another role, the database no longer holds its former owner back.
    assert_eq!(
        run(&mut root, "ALTER DATABASE zdb OWNER TO cr").await,
        done("ALTER DATABASE")
    );
    assert_eq!(run(&mut root, "DROP ROLE zed").await, done("DROP ROLE"));
    assert_eq!(
        run(&mut cr, "DROP DATABASE zdb").await,
        done("DROP DATABASE")
    );

    server.abort();
}

/// Start a server over a fresh [`MockCluster`]; the cluster stays reachable for planting rows.
async fn start_cluster() -> (
    std::net::SocketAddr,
    Arc<dyn DatabaseCluster>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));
    (addr, cluster, server)
}

/// A role recorded as the owner of a database keeps its name, and no role is renamed to the name
/// of one, until the database is given to another role: the record names the role for the whole
/// server and a rename in one database moves nothing outside it.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one cluster walked through each refusal in order"
)]
async fn a_database_owner_keeps_its_name_and_no_role_takes_it() {
    let (addr, _cluster, server) = start_cluster().await;
    let err = |code: &str| Outcome::Error(code.to_owned());
    let done = |tag: &str| Outcome::Done(tag.to_owned());
    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in [
        "CREATE ROLE cr LOGIN CREATEROLE",
        "CREATE ROLE zed LOGIN CREATEDB",
        "CREATE ROLE other",
        "CREATE ROLE plain LOGIN",
        "GRANT zed TO cr WITH ADMIN OPTION",
    ] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }
    let mut zed = connect_as(addr, "nusadb", "zed").await.unwrap();
    assert_eq!(
        run(&mut zed, "CREATE DATABASE zdb").await,
        done("CREATE DATABASE")
    );
    let mut cr = connect_as(addr, "nusadb", "cr").await.unwrap();
    let mut plain = connect_as(addr, "nusadb", "plain").await.unwrap();

    // The owner keeps its name: for a role that may rename it, a superuser, a superuser acting as
    // such a role, over the extended protocol and inside a block (which the refusal fails). A
    // session that may not rename it is refused for that first.
    assert_eq!(
        run(&mut plain, "ALTER ROLE zed RENAME TO zed2").await,
        err("42501")
    );
    assert_eq!(
        run(&mut cr, "ALTER ROLE zed RENAME TO zed2").await,
        err("2BP01")
    );
    assert_eq!(
        run(&mut root, "ALTER USER zed RENAME TO zed2").await,
        err("2BP01")
    );
    assert_eq!(run(&mut root, "SET ROLE cr").await, done("SET"));
    assert_eq!(
        run(&mut root, "ALTER ROLE zed RENAME TO zed2").await,
        err("2BP01")
    );
    assert_eq!(run(&mut root, "RESET ROLE").await, done("SET"));
    assert_eq!(
        run_extended(&mut root, "ALTER ROLE zed RENAME TO zed2").await,
        err("2BP01")
    );
    assert_eq!(run(&mut root, "BEGIN").await, done("BEGIN"));
    assert_eq!(
        run(&mut root, "ALTER ROLE zed RENAME TO zed2").await,
        err("2BP01")
    );
    assert_eq!(run(&mut root, "SELECT 1").await, err("25P02"));
    assert_eq!(run(&mut root, "ROLLBACK").await, done("ROLLBACK"));

    // No role takes an owner's name, also in a database where no role of that name exists.
    let mut root_z = connect_as(addr, "zdb", "nusadb-root").await.unwrap();
    assert_eq!(
        run(&mut root_z, "CREATE ROLE other").await,
        done("CREATE ROLE")
    );
    assert_eq!(
        run(&mut root_z, "ALTER ROLE other RENAME TO zed").await,
        err("2BP01")
    );
    assert_eq!(
        run_extended(&mut root_z, "ALTER ROLE other RENAME TO zed").await,
        err("2BP01")
    );
    assert_eq!(
        run(&mut root_z, "ALTER ROLE other RENAME TO other2").await,
        done("ALTER ROLE")
    );
    // The bootstrap superuser, which owns the default database of a server, keeps its name and
    // gives it to no role.
    for sql in [
        "ALTER ROLE \"nusadb-root\" RENAME TO root2",
        "ALTER ROLE other RENAME TO \"nusadb-root\"",
    ] {
        assert_eq!(run(&mut root, sql).await, err("42601"), "{sql}");
    }
    assert_eq!(
        scalar(
            &mut root,
            "SELECT owner FROM nusadb_databases WHERE name = 'zdb'"
        )
        .await,
        "zed"
    );
    assert_eq!(
        scalar(
            &mut root,
            "SELECT count(*) FROM nusadb_roles WHERE name IN ('zed', 'other')"
        )
        .await,
        "2"
    );

    // Given to another role, the database no longer holds either name.
    assert_eq!(
        run(&mut root, "ALTER DATABASE zdb OWNER TO cr").await,
        done("ALTER DATABASE")
    );
    assert_eq!(
        run(&mut cr, "ALTER ROLE zed RENAME TO zed2").await,
        done("ALTER ROLE")
    );
    assert_eq!(
        run(&mut root_z, "ALTER ROLE other2 RENAME TO zed").await,
        done("ALTER ROLE")
    );
    // A role made later under the old name owns no database.
    assert_eq!(
        run(&mut root, "CREATE ROLE zed LOGIN").await,
        done("CREATE ROLE")
    );
    let mut new_zed = connect_as(addr, "nusadb", "zed").await.unwrap();
    assert_eq!(run(&mut new_zed, "DROP DATABASE zdb").await, err("42501"));
    assert_eq!(
        scalar(
            &mut root,
            "SELECT count(*) FROM nusadb_databases WHERE owner IN ('zed', 'zed2')"
        )
        .await,
        "0"
    );

    server.abort();
}

/// A rename open in a block holds both names, so neither can be recorded as the owner of a
/// database meanwhile; a database recorded under the name first keeps the role from being renamed.
#[tokio::test]
async fn a_rename_and_a_database_owner_record_do_not_cross() {
    let (addr, _cluster, server) = start_cluster().await;
    let err = |code: &str| Outcome::Error(code.to_owned());
    let done = |tag: &str| Outcome::Done(tag.to_owned());
    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in [
        "CREATE ROLE zed LOGIN CREATEDB",
        "CREATE ROLE ren LOGIN CREATEDB",
    ] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }
    let mut zed = connect_as(addr, "nusadb", "zed").await.unwrap();
    assert_eq!(
        run(&mut zed, "CREATE DATABASE zdb").await,
        done("CREATE DATABASE")
    );
    let mut ren = connect_as(addr, "nusadb", "ren").await.unwrap();
    let mut renamer = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        assert_eq!(
            run(&mut root, "ALTER DATABASE zdb OWNER TO zed").await,
            done("ALTER DATABASE"),
            "{level}"
        );
        begin_reading(&mut renamer, level).await;
        assert_eq!(
            run(&mut renamer, "ALTER ROLE ren RENAME TO ren2").await,
            done("ALTER ROLE"),
            "{level}"
        );
        for sql in [
            "ALTER DATABASE zdb OWNER TO ren",
            "ALTER DATABASE zdb OWNER TO ren2",
        ] {
            assert_eq!(run(&mut root, sql).await, err("40001"), "{level}: {sql}");
        }
        assert_eq!(
            run(&mut ren, "CREATE DATABASE rdb").await,
            err("40001"),
            "{level}"
        );
        assert_eq!(run(&mut renamer, "COMMIT").await, done("COMMIT"), "{level}");
        // Afterwards the old name is no role, so it neither owns nor creates a database.
        assert_eq!(
            run(&mut root, "ALTER DATABASE zdb OWNER TO ren").await,
            err("42704"),
            "{level}"
        );
        assert_eq!(
            run(&mut ren, "CREATE DATABASE rdb").await,
            err("42501"),
            "{level}"
        );
        assert_eq!(
            scalar(
                &mut root,
                "SELECT count(*) FROM nusadb_databases WHERE owner = 'ren' OR name = 'rdb'"
            )
            .await,
            "0",
            "{level}"
        );
        // Recorded under the new name first, the database keeps the role from moving on.
        assert_eq!(
            run(&mut root, "ALTER DATABASE zdb OWNER TO ren2").await,
            done("ALTER DATABASE"),
            "{level}"
        );
        begin_reading(&mut renamer, level).await;
        assert_eq!(
            run(&mut renamer, "ALTER ROLE ren2 RENAME TO ren").await,
            err("2BP01"),
            "{level}"
        );
        assert_eq!(
            run(&mut renamer, "ROLLBACK").await,
            done("ROLLBACK"),
            "{level}"
        );
        assert_eq!(
            run(&mut root, "ALTER DATABASE zdb OWNER TO zed").await,
            done("ALTER DATABASE"),
            "{level}"
        );
        assert_eq!(
            run(&mut root, "ALTER ROLE ren2 RENAME TO ren").await,
            done("ALTER ROLE"),
            "{level}"
        );
    }
    server.abort();
}

/// Rows naming a role that the role catalog does not hold: memberships on either side, grants
/// held or made on objects and columns, and owners.
const DANGLING_NAMES: &str = "SELECT count(*) FROM (SELECT role AS n FROM nusadb_role_members \
                              UNION ALL SELECT member FROM nusadb_role_members \
                              UNION ALL SELECT grantee FROM nusadb_privileges \
                              UNION ALL SELECT grantor FROM nusadb_privileges \
                              UNION ALL SELECT grantee FROM nusadb_column_privileges \
                              UNION ALL SELECT grantor FROM nusadb_column_privileges \
                              UNION ALL SELECT owner FROM nusadb_owners) AS named \
                              WHERE n NOT IN (SELECT name FROM nusadb_roles) \
                              AND n NOT IN ('public', 'nusadb-root')";

/// The rows that name `name` in the membership, privilege, column privilege and owner catalogs.
fn rows_naming(name: &str) -> String {
    format!(
        "SELECT count(*) FROM (SELECT role AS n FROM nusadb_role_members \
         UNION ALL SELECT member FROM nusadb_role_members \
         UNION ALL SELECT grantee FROM nusadb_privileges \
         UNION ALL SELECT grantor FROM nusadb_privileges \
         UNION ALL SELECT grantee FROM nusadb_column_privileges \
         UNION ALL SELECT grantor FROM nusadb_column_privileges \
         UNION ALL SELECT owner FROM nusadb_owners) AS named WHERE n = '{name}'"
    )
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "every statement on either name raced with a rename, in both orders, at each \
              isolation level"
)]
async fn a_rename_never_leaves_a_row_under_a_name_no_role_has() {
    let err = |code: &str| Outcome::Error(code.to_owned());
    // The statement each cell races with `ALTER ROLE x RENAME TO y` (fresh names per cell), and
    // what it answers when it comes first while `x` exists: done, or refused before it holds
    // anything.
    let races: [(&str, Option<&str>); 9] = [
        ("GRANT @x TO cr", None),
        ("GRANT s4 TO @x", None),
        ("GRANT SELECT ON t TO @x", None),
        ("GRANT UPDATE (v) ON t TO @x", None),
        ("ALTER TABLE t2 OWNER TO @x", None),
        ("CREATE ROLE @y", None),
        ("CREATE ROLE @x", Some("42710")),
        ("DROP ROLE @x", None),
        ("DROP ROLE IF EXISTS @y", None),
    ];
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        let (addr, _cluster, server) = start_cluster().await;
        let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        for sql in [
            "CREATE ROLE cr LOGIN CREATEROLE",
            "CREATE ROLE s4",
            "CREATE TABLE t (id INT, v INT)",
            "CREATE TABLE t2 (id INT)",
            "GRANT SELECT ON t TO s4 WITH GRANT OPTION",
            "GRANT UPDATE (v) ON t TO s4",
            "ALTER TABLE t2 OWNER TO cr",
        ] {
            assert!(
                matches!(run(&mut root, sql).await, Outcome::Done(_)),
                "{sql}"
            );
        }
        let mut a = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        let mut b = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        let mut cell = 0;
        for (template, refused_first) in races {
            for (rename_first, survivor_ends_first) in
                [(true, true), (true, false), (false, true), (false, false)]
            {
                cell += 1;
                let (x, y) = (format!("x{cell}"), format!("y{cell}"));
                let other = template.replace("@x", &x).replace("@y", &y);
                let rename = format!("ALTER ROLE {x} RENAME TO {y}");
                let context = format!("{level}: {other} / {rename}, rename first {rename_first}");
                assert!(
                    matches!(
                        run(&mut root, &format!("CREATE ROLE {x}")).await,
                        Outcome::Done(_)
                    ),
                    "{context}"
                );
                begin_reading(&mut a, level).await;
                begin_reading(&mut b, level).await;
                let (first, second) = if rename_first {
                    (&rename, &other)
                } else {
                    (&other, &rename)
                };
                // The second statement goes over the extended protocol in every other cell.
                let extended = cell % 2 == 0;
                let first_out = run(&mut a, first).await;
                let refused = !rename_first && refused_first.is_some();
                let rename_won = if refused {
                    assert_eq!(
                        first_out,
                        err(refused_first.unwrap_or_default()),
                        "{context}"
                    );
                    // A refused statement leaves nothing held: the rename goes through.
                    assert_eq!(
                        run_either(&mut b, second, extended).await,
                        Outcome::Done("ALTER ROLE".to_owned()),
                        "{context}"
                    );
                    assert_eq!(
                        run(&mut a, "ROLLBACK").await,
                        Outcome::Done("ROLLBACK".to_owned())
                    );
                    assert_eq!(
                        run(&mut b, "COMMIT").await,
                        Outcome::Done("COMMIT".to_owned())
                    );
                    true
                } else {
                    assert!(
                        matches!(first_out, Outcome::Done(_)),
                        "{context}: {first_out:?}"
                    );
                    assert_eq!(
                        run_either(&mut b, second, extended).await,
                        err("40001"),
                        "{context}"
                    );
                    if survivor_ends_first {
                        assert_eq!(
                            run(&mut a, "COMMIT").await,
                            Outcome::Done("COMMIT".to_owned()),
                            "{context}"
                        );
                        assert_eq!(
                            run(&mut b, "ROLLBACK").await,
                            Outcome::Done("ROLLBACK".to_owned()),
                            "{context}"
                        );
                    } else {
                        assert_eq!(
                            run(&mut b, "ROLLBACK").await,
                            Outcome::Done("ROLLBACK".to_owned()),
                            "{context}"
                        );
                        assert_eq!(
                            run(&mut a, "COMMIT").await,
                            Outcome::Done("COMMIT".to_owned()),
                            "{context}"
                        );
                    }
                    rename_first
                };
                assert_eq!(scalar(&mut root, DANGLING_NAMES).await, "0", "{context}");
                let exists =
                    |name: &str| format!("SELECT count(*) FROM nusadb_roles WHERE name = '{name}'");
                if rename_won {
                    assert_eq!(scalar(&mut root, &exists(&x)).await, "0", "{context}");
                    assert_eq!(scalar(&mut root, &exists(&y)).await, "1", "{context}");
                    // A role made later under the old name starts with nothing.
                    assert!(
                        matches!(
                            run(&mut root, &format!("CREATE ROLE {x}")).await,
                            Outcome::Done(_)
                        ),
                        "{context}"
                    );
                    assert_eq!(scalar(&mut root, &rows_naming(&x)).await, "0", "{context}");
                }
            }
        }
        server.abort();
    }
}

/// Rows naming a role that the role catalog does not hold, in every catalog that names roles:
/// memberships, grants held or made on objects and columns, owners and policy role lists.
const DANGLING_ANYWHERE: &str = "SELECT count(*) FROM (SELECT role AS n FROM nusadb_role_members \
                                 UNION ALL SELECT member FROM nusadb_role_members \
                                 UNION ALL SELECT grantee FROM nusadb_privileges \
                                 UNION ALL SELECT grantor FROM nusadb_privileges \
                                 UNION ALL SELECT grantee FROM nusadb_column_privileges \
                                 UNION ALL SELECT grantor FROM nusadb_column_privileges \
                                 UNION ALL SELECT owner FROM nusadb_owners \
                                 UNION ALL SELECT unnest(string_to_array(roles, ',')) \
                                 FROM nusadb_policies) AS named \
                                 WHERE n NOT IN (SELECT name FROM nusadb_roles) \
                                 AND n NOT IN ('public', 'nusadb-root')";

/// The statements that make a row naming the role `@x`, each raced with `DROP ROLE @x`.
const NAMING_STATEMENTS: [&str; 8] = [
    "GRANT SELECT ON t TO @x",
    "GRANT UPDATE (v) ON t TO @x",
    "GRANT USAGE ON SCHEMA s TO @x",
    "GRANT USAGE ON SEQUENCE q TO @x",
    "GRANT EXECUTE ON FUNCTION f() TO @x",
    "GRANT CONNECT ON DATABASE nusadb TO @x",
    "CREATE POLICY p@x ON t TO @x USING (true)",
    "ALTER TABLE t2 OWNER TO @x",
];

/// A cluster whose default database holds the objects [`NAMING_STATEMENTS`] name.
async fn naming_fixture() -> (
    std::net::SocketAddr,
    tokio::task::JoinHandle<std::io::Result<()>>,
    Connection<TcpStream>,
) {
    let (addr, _cluster, server) = start_cluster().await;
    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in [
        "CREATE TABLE t (id INT, v INT)",
        "CREATE TABLE t2 (id INT)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE SCHEMA s",
        "CREATE SEQUENCE q",
        "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$",
    ] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }
    (addr, server, root)
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "every statement that names a role raced with a drop of it, in both orders, at each \
              isolation level"
)]
async fn a_drop_never_leaves_a_privilege_or_policy_naming_the_dropped_role() {
    let err = |code: &str| Outcome::Error(code.to_owned());
    let done = |tag: &str| Outcome::Done(tag.to_owned());
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        let (addr, server, mut root) = naming_fixture().await;
        let mut a = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        let mut b = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        let mut cell = 0;
        for template in NAMING_STATEMENTS {
            for (drop_first, survivor_ends_first) in
                [(true, true), (true, false), (false, true), (false, false)]
            {
                cell += 1;
                let x = format!("x{cell}");
                let other = template.replace("@x", &x);
                let drop = format!("DROP ROLE {x}");
                let context = format!("{level}: {other} / {drop}, drop first {drop_first}");
                assert_eq!(
                    run(&mut root, &format!("CREATE ROLE {x}")).await,
                    done("CREATE ROLE"),
                    "{context}"
                );
                begin_reading(&mut a, level).await;
                begin_reading(&mut b, level).await;
                let (first, second) = if drop_first {
                    (&drop, &other)
                } else {
                    (&other, &drop)
                };
                let first_out = run(&mut a, first).await;
                assert!(
                    matches!(first_out, Outcome::Done(_)),
                    "{context}: {first_out:?}"
                );
                // The second statement goes over the extended protocol in every other cell.
                assert_eq!(
                    run_either(&mut b, second, cell % 2 == 0).await,
                    err("40001"),
                    "{context}"
                );
                let (ends_first, ends_last, last) = if survivor_ends_first {
                    (&mut a, &mut b, "ROLLBACK")
                } else {
                    (&mut b, &mut a, "COMMIT")
                };
                let first_end = if survivor_ends_first {
                    "COMMIT"
                } else {
                    "ROLLBACK"
                };
                assert_eq!(
                    run(ends_first, first_end).await,
                    done(first_end),
                    "{context}"
                );
                assert_eq!(run(ends_last, last).await, done(last), "{context}");
                assert_eq!(scalar(&mut root, DANGLING_ANYWHERE).await, "0", "{context}");
                if drop_first {
                    // A role made later under the dropped name starts with nothing.
                    assert_eq!(
                        run(&mut root, &format!("CREATE ROLE {x}")).await,
                        done("CREATE ROLE"),
                        "{context}"
                    );
                    assert_eq!(scalar(&mut root, &rows_naming(&x)).await, "0", "{context}");
                }
                assert!(
                    matches!(
                        run(&mut root, "ALTER TABLE t2 OWNER TO \"nusadb-root\"").await,
                        Outcome::Done(_)
                    ),
                    "{context}"
                );
            }
        }
        // Committed after the drop's transaction began, the row is still seen, and refuses it.
        for template in NAMING_STATEMENTS {
            cell += 1;
            let x = format!("x{cell}");
            let other = template.replace("@x", &x);
            assert_eq!(
                run(&mut root, &format!("CREATE ROLE {x}")).await,
                done("CREATE ROLE")
            );
            begin_reading(&mut a, level).await;
            assert!(
                matches!(run(&mut root, &other).await, Outcome::Done(_)),
                "{level}: {other}"
            );
            assert_eq!(
                run(&mut a, &format!("DROP ROLE {x}")).await,
                err("2BP01"),
                "{level}: {other}"
            );
            assert_eq!(run(&mut a, "ROLLBACK").await, done("ROLLBACK"));
            assert!(
                matches!(
                    run(&mut root, "ALTER TABLE t2 OWNER TO \"nusadb-root\"").await,
                    Outcome::Done(_)
                ),
                "{level}"
            );
        }
        // Dropped after the grant's transaction began, the role is not found by the grant.
        for template in NAMING_STATEMENTS
            .iter()
            .filter(|t| !t.starts_with("CREATE POLICY"))
        {
            cell += 1;
            let x = format!("x{cell}");
            let other = template.replace("@x", &x);
            assert_eq!(
                run(&mut root, &format!("CREATE ROLE {x}")).await,
                done("CREATE ROLE")
            );
            begin_reading(&mut b, level).await;
            assert_eq!(
                run(&mut root, &format!("DROP ROLE {x}")).await,
                done("DROP ROLE")
            );
            assert_eq!(run(&mut b, &other).await, err("42704"), "{level}: {other}");
            assert_eq!(run(&mut b, "ROLLBACK").await, done("ROLLBACK"));
        }
        assert_eq!(scalar(&mut root, DANGLING_ANYWHERE).await, "0", "{level}");
        server.abort();
    }
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "each order of a drop and a database owner record, at each isolation level"
)]
async fn a_drop_and_a_database_owner_record_do_not_cross() {
    let (addr, _cluster, server) = start_cluster().await;
    let err = |code: &str| Outcome::Error(code.to_owned());
    let done = |tag: &str| Outcome::Done(tag.to_owned());
    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    let mut dropper = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    assert_eq!(
        run(&mut root, "CREATE ROLE zed LOGIN CREATEDB").await,
        done("CREATE ROLE")
    );
    let mut zed = connect_as(addr, "nusadb", "zed").await.unwrap();
    assert_eq!(
        run(&mut zed, "CREATE DATABASE zdb").await,
        done("CREATE DATABASE")
    );
    let missing_owner = "SELECT count(*) FROM nusadb_databases WHERE owner NOT IN \
                         (SELECT name FROM nusadb_roles) AND owner <> 'nusadb-root'";
    for (round, level) in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"]
        .into_iter()
        .enumerate()
    {
        // The drop first: while it is open, neither statement records the name, and afterwards
        // the name is no role.
        let ren = format!("ren{round}");
        assert_eq!(
            run(&mut root, &format!("CREATE ROLE {ren} LOGIN CREATEDB")).await,
            done("CREATE ROLE")
        );
        let mut login = connect_as(addr, "nusadb", &ren).await.unwrap();
        begin_reading(&mut dropper, level).await;
        assert_eq!(
            run(&mut dropper, &format!("DROP ROLE {ren}")).await,
            done("DROP ROLE"),
            "{level}"
        );
        assert_eq!(
            run(&mut root, &format!("ALTER DATABASE zdb OWNER TO {ren}")).await,
            err("40001"),
            "{level}"
        );
        assert_eq!(
            run(&mut login, &format!("CREATE DATABASE {ren}db")).await,
            err("40001"),
            "{level}"
        );
        assert_eq!(run(&mut dropper, "COMMIT").await, done("COMMIT"));
        assert_eq!(
            run(&mut root, &format!("ALTER DATABASE zdb OWNER TO {ren}")).await,
            err("42704"),
            "{level}"
        );
        assert_eq!(
            run(&mut login, &format!("CREATE DATABASE {ren}db")).await,
            err("42501"),
            "{level}"
        );
        // The record first, made after the drop's transaction began: the drop sees it.
        let own = format!("own{round}");
        assert_eq!(
            run(&mut root, &format!("CREATE ROLE {own} LOGIN CREATEDB")).await,
            done("CREATE ROLE")
        );
        let mut owner = connect_as(addr, "nusadb", &own).await.unwrap();
        for record in [
            format!("CREATE DATABASE {own}db"),
            format!("ALTER DATABASE zdb OWNER TO {own}"),
        ] {
            begin_reading(&mut dropper, level).await;
            let recorder = if record.starts_with("CREATE") {
                &mut owner
            } else {
                &mut root
            };
            assert!(
                matches!(run(recorder, &record).await, Outcome::Done(_)),
                "{level}: {record}"
            );
            assert_eq!(
                run(&mut dropper, &format!("DROP ROLE {own}")).await,
                err("2BP01"),
                "{level}: {record}"
            );
            assert_eq!(run(&mut dropper, "ROLLBACK").await, done("ROLLBACK"));
            for sql in [
                format!("ALTER DATABASE {own}db OWNER TO zed"),
                "ALTER DATABASE zdb OWNER TO zed".to_owned(),
            ] {
                assert!(
                    matches!(run(&mut root, &sql).await, Outcome::Done(_)),
                    "{level}: {sql}"
                );
            }
        }
        assert_eq!(
            run(&mut root, &format!("DROP ROLE {own}")).await,
            done("DROP ROLE")
        );
        // Run at once, from two sessions, a drop and a record of one name never both succeed.
        for i in 0..20 {
            let name = format!("c{round}x{i}");
            assert_eq!(
                run(&mut root, &format!("CREATE ROLE {name} LOGIN CREATEDB")).await,
                done("CREATE ROLE")
            );
            let mut creator = connect_as(addr, "nusadb", &name).await.unwrap();
            let drop = format!("DROP ROLE {name}");
            let create = format!("CREATE DATABASE {name}db");
            let (dropped, created) =
                tokio::join!(run(&mut dropper, &drop), run(&mut creator, &create));
            assert!(
                !(dropped == done("DROP ROLE") && created == done("CREATE DATABASE")),
                "{level}: {name}"
            );
            if created == done("CREATE DATABASE") {
                assert!(
                    matches!(
                        run(&mut root, &format!("ALTER DATABASE {name}db OWNER TO zed")).await,
                        Outcome::Done(_)
                    ),
                    "{level}: {name}"
                );
            }
            assert_eq!(
                scalar(&mut root, missing_owner).await,
                "0",
                "{level}: {name}"
            );
        }
    }
    server.abort();
}

/// `DROP ROLE a, b` holds every name it drops, not only the first: a membership, a grant or an owner
/// another open transaction gives to any of them, before or after the drop, is refused with `40001`,
/// and no row is left naming a dropped role.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "each name of the list raced in both orders at each isolation level"
)]
async fn a_drop_of_several_roles_holds_every_name_it_drops() {
    let err = |code: &str| Outcome::Error(code.to_owned());
    let done = |tag: &str| Outcome::Done(tag.to_owned());
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        let (addr, server, mut root) = naming_fixture().await;
        assert_eq!(
            run(&mut root, "CREATE ROLE cr LOGIN CREATEROLE").await,
            done("CREATE ROLE")
        );
        let mut a = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        let mut b = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        let mut cell = 0;
        for other in [
            "GRANT @n TO cr",
            "GRANT SELECT ON t TO @n",
            "GRANT UPDATE (v) ON t TO @n",
            "ALTER TABLE t2 OWNER TO @n",
        ] {
            // The name raced is the first, a middle or the last of the three the drop lists.
            for position in 0..3 {
                for drop_first in [true, false] {
                    cell += 1;
                    let names: Vec<String> = (0..3).map(|i| format!("m{cell}x{i}")).collect();
                    let raced = &names[position];
                    let other = other.replace("@n", raced);
                    let drop = format!("DROP ROLE {}", names.join(", "));
                    let context = format!("{level}: {other} / {drop}, drop first {drop_first}");
                    for name in &names {
                        assert_eq!(
                            run(&mut root, &format!("CREATE ROLE {name}")).await,
                            done("CREATE ROLE"),
                            "{context}"
                        );
                    }
                    begin_reading(&mut a, level).await;
                    begin_reading(&mut b, level).await;
                    let (first, second) = if drop_first {
                        (&drop, &other)
                    } else {
                        (&other, &drop)
                    };
                    let first_out = run(&mut a, first).await;
                    assert!(
                        matches!(first_out, Outcome::Done(_)),
                        "{context}: {first_out:?}"
                    );
                    assert_eq!(
                        run_either(&mut b, second, cell % 2 == 0).await,
                        err("40001"),
                        "{context}"
                    );
                    assert_eq!(run(&mut b, "ROLLBACK").await, done("ROLLBACK"));
                    assert_eq!(run(&mut a, "COMMIT").await, done("COMMIT"), "{context}");
                    assert_eq!(scalar(&mut root, DANGLING_ANYWHERE).await, "0", "{context}");
                    let left = if drop_first { "0" } else { "3" };
                    assert_eq!(
                        scalar(
                            &mut root,
                            &format!(
                                "SELECT count(*) FROM nusadb_roles WHERE name LIKE 'm{cell}x%'"
                            )
                        )
                        .await,
                        left,
                        "{context}"
                    );
                    assert!(
                        matches!(
                            run(&mut root, "ALTER TABLE t2 OWNER TO \"nusadb-root\"").await,
                            Outcome::Done(_)
                        ),
                        "{context}"
                    );
                }
            }
        }
        server.abort();
    }
}

/// Role statements on different names, in two transactions open at once, do not refuse each other:
/// the names they hold are held one by one.
#[tokio::test]
async fn role_statements_on_different_names_do_not_refuse_each_other() {
    let done = |tag: &str| Outcome::Done(tag.to_owned());
    // Pairs of statements that hold different names, the first exclusive in each but one.
    let pairs = [
        ("CREATE ROLE u1", "CREATE ROLE u2"),
        ("DROP ROLE v1", "DROP ROLE v2"),
        ("CREATE ROLE u1", "GRANT s4 TO m1"),
        ("DROP ROLE v1", "GRANT SELECT ON t TO m1"),
        ("ALTER ROLE w1 RENAME TO w2", "CREATE ROLE u2"),
        ("DROP ROLE v1", "CREATE POLICY pv ON t TO m1 USING (true)"),
        ("CREATE ROLE u1", "ALTER TABLE t2 OWNER TO m1"),
    ];
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        for (first, second) in pairs {
            let (addr, server, mut root) = naming_fixture().await;
            for sql in [
                "CREATE ROLE v1",
                "CREATE ROLE v2",
                "CREATE ROLE w1",
                "CREATE ROLE s4",
                "CREATE ROLE m1",
            ] {
                assert_eq!(run(&mut root, sql).await, done("CREATE ROLE"), "{sql}");
            }
            let mut a = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
            let mut b = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
            let context = format!("{level}: {first} / {second}");
            begin_reading(&mut a, level).await;
            begin_reading(&mut b, level).await;
            assert!(
                matches!(run(&mut a, first).await, Outcome::Done(_)),
                "{context}"
            );
            let second_out = run(&mut b, second).await;
            assert!(
                matches!(second_out, Outcome::Done(_)),
                "{context}: {second_out:?}"
            );
            assert_eq!(run(&mut a, "COMMIT").await, done("COMMIT"), "{context}");
            // A serializable transaction of either may still fail at COMMIT when the other changed
            // the role catalogs; the statements themselves were not refused.
            let second_end = run(&mut b, "COMMIT").await;
            if level != "SERIALIZABLE" {
                assert_eq!(second_end, done("COMMIT"), "{context}");
            }
            server.abort();
        }
    }
}

/// What a role records under its own name, as the owner of what it creates or the grantor of what
/// it grants: each raced with a rename of the role and, the creations, with a drop of it. `@x` is
/// the role; it owns `own@x` before the cell starts.
const OWN_NAME_STATEMENTS: [&str; 7] = [
    "CREATE TABLE tb@x (i INT)",
    "CREATE SEQUENCE sq@x",
    "CREATE VIEW vw@x AS SELECT 1 AS one",
    "CREATE FUNCTION fn@x() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$",
    "CREATE TYPE ty@x AS ENUM ('a')",
    "GRANT SELECT ON own@x TO carol",
    "GRANT UPDATE (i) ON own@x TO carol",
];

/// A role's own statement that records its name (as an owner or a grantor) and a rename or a drop
/// of that role, in two open transactions, never both commit: whichever comes second gets `40001`,
/// in either order, at every isolation level, and no row is left naming a role that is gone.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "each statement raced with a rename and a drop, in both orders, at each isolation level"
)]
async fn a_role_s_own_statement_and_its_rename_or_drop_never_both_commit() {
    let done = |tag: &str| Outcome::Done(tag.to_owned());
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        let (addr, _cluster, server) = start_cluster().await;
        let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        for sql in [
            "CREATE ROLE carol",
            "CREATE ROLE owners",
            "GRANT CREATE ON SCHEMA public TO owners",
        ] {
            assert!(
                matches!(run(&mut root, sql).await, Outcome::Done(_)),
                "{sql}"
            );
        }
        let mut admin = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
        let mut cell = 0;
        for renaming in [true, false] {
            for template in OWN_NAME_STATEMENTS {
                // Dropping a role that owns or granted anything is refused whatever runs beside it.
                if !renaming && template.starts_with("GRANT") {
                    continue;
                }
                for (admin_first, survivor_ends_first) in
                    [(true, true), (true, false), (false, true), (false, false)]
                {
                    cell += 1;
                    let x = format!("x{cell}");
                    let own = template.replace("@x", &x);
                    let change = if renaming {
                        format!("ALTER ROLE {x} RENAME TO y{cell}")
                    } else {
                        format!("DROP ROLE {x}")
                    };
                    let context = format!("{level}: {own} / {change}, admin first {admin_first}");
                    for sql in [
                        format!("CREATE ROLE {x} LOGIN"),
                        format!("GRANT owners TO {x}"),
                    ] {
                        assert!(
                            matches!(run(&mut root, &sql).await, Outcome::Done(_)),
                            "{context}: {sql}"
                        );
                    }
                    if template.starts_with("GRANT") {
                        for sql in [
                            format!("CREATE TABLE own{x} (i INT)"),
                            format!("ALTER TABLE own{x} OWNER TO {x}"),
                        ] {
                            assert!(
                                matches!(run(&mut root, &sql).await, Outcome::Done(_)),
                                "{context}: {sql}"
                            );
                        }
                    }
                    let mut role = connect_as(addr, "nusadb", &x).await.unwrap();
                    begin_reading(&mut role, level).await;
                    begin_reading(&mut admin, level).await;
                    // The second statement goes over the extended protocol in every other cell.
                    let extended = cell % 2 == 0;
                    let (first, second): (&mut Connection<TcpStream>, _) = if admin_first {
                        (&mut admin, &mut role)
                    } else {
                        (&mut role, &mut admin)
                    };
                    let (first_sql, second_sql) = if admin_first {
                        (&change, &own)
                    } else {
                        (&own, &change)
                    };
                    let first_out = run(first, first_sql).await;
                    assert!(
                        matches!(first_out, Outcome::Done(_)),
                        "{context}: {first_out:?}"
                    );
                    assert_eq!(
                        run_either(second, second_sql, extended).await,
                        Outcome::Error("40001".to_owned()),
                        "{context}"
                    );
                    if survivor_ends_first {
                        assert_eq!(run(first, "COMMIT").await, done("COMMIT"), "{context}");
                        assert_eq!(run(second, "ROLLBACK").await, done("ROLLBACK"), "{context}");
                    } else {
                        assert_eq!(run(second, "ROLLBACK").await, done("ROLLBACK"), "{context}");
                        assert_eq!(run(first, "COMMIT").await, done("COMMIT"), "{context}");
                    }
                    assert_eq!(scalar(&mut root, DANGLING_ANYWHERE).await, "0", "{context}");
                    if admin_first {
                        // A role made later under the old name owns and granted nothing.
                        assert_eq!(
                            run(&mut root, &format!("CREATE ROLE {x}")).await,
                            done("CREATE ROLE"),
                            "{context}"
                        );
                        assert_eq!(scalar(&mut root, &rows_naming(&x)).await, "0", "{context}");
                    }
                }
            }
        }
        server.abort();
    }
}

/// Run `sql` over the extended protocol when `extended`, else as a simple query.
async fn run_either(client: &mut Connection<TcpStream>, sql: &str, extended: bool) -> Outcome {
    if extended {
        run_extended(client, sql).await
    } else {
        run(client, sql).await
    }
}

/// Membership rows already naming the new name, as an earlier release could leave them, are gone
/// before the role takes the name: the renamed role has only the memberships it had.
#[tokio::test]
async fn a_renamed_role_takes_no_membership_left_under_its_new_name() {
    let (addr, cluster, server) = start_cluster().await;
    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in [
        "CREATE ROLE s4 SUPERUSER",
        "CREATE ROLE x LOGIN",
        "CREATE ROLE m LOGIN",
        "CREATE ROLE team",
        "GRANT team TO x",
    ] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }
    let engine = cluster.open("nusadb").unwrap().unwrap();
    let txn = engine.begin(IsolationLevel::default()).unwrap();
    for (role, member) in [("s4", "y"), ("y", "m")] {
        nusadb_sql::rbac::insert_membership(&*engine, txn, role, member, true).unwrap();
    }
    engine.commit(txn).unwrap();
    assert_eq!(
        run(&mut root, "ALTER ROLE x RENAME TO y").await,
        Outcome::Done("ALTER ROLE".to_owned())
    );
    assert_eq!(
        column_values(
            &mut root,
            "SELECT role || '>' || member FROM nusadb_role_members ORDER BY 1"
        )
        .await,
        vec!["team>y".to_owned()]
    );
    let mut y = connect_as(addr, "nusadb", "y").await.unwrap();
    assert_eq!(
        run(&mut y, "SET ROLE s4").await,
        Outcome::Error("42501".to_owned())
    );
    assert_eq!(
        run(&mut y, "SET ROLE team").await,
        Outcome::Done("SET".to_owned())
    );
    let mut m = connect_as(addr, "nusadb", "m").await.unwrap();
    assert_eq!(
        run(&mut m, "SET ROLE y").await,
        Outcome::Error("42501".to_owned())
    );
    server.abort();
}

// --- LISTEN / NOTIFY async pub/sub --------------------------

/// Read the next backend frame, expecting an asynchronous `NotificationResponse`. Returns
/// `(pid, channel, payload)`.
async fn next_notification(client: &mut Connection<TcpStream>) -> (u32, String, String) {
    let frame = client
        .read_frame()
        .await
        .unwrap()
        .expect("server closed before delivering a notification");
    match BackendMessage::decode(&frame).unwrap() {
        BackendMessage::NotificationResponse {
            pid,
            channel,
            payload,
        } => (pid, channel, payload),
        other => panic!("expected NotificationResponse, got {other:?}"),
    }
}

#[tokio::test]
async fn notify_delivers_to_a_listener_on_the_same_channel() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    // A listens on `orders`; a repeat LISTEN is a harmless no-op.
    let mut a = connect(addr, "nusadb").await.expect("connect a");
    assert_eq!(
        run(&mut a, "LISTEN orders").await,
        Outcome::Done("LISTEN".to_owned())
    );
    assert_eq!(
        run(&mut a, "LISTEN orders").await,
        Outcome::Done("LISTEN".to_owned())
    );

    // B notifies the channel with a payload.
    let mut b = connect(addr, "nusadb").await.expect("connect b");
    assert_eq!(
        run(&mut b, "NOTIFY orders, 'row 42'").await,
        Outcome::Done("NOTIFY".to_owned())
    );

    // A receives it asynchronously while idle.
    let (_pid, channel, payload) = next_notification(&mut a).await;
    assert_eq!(channel, "orders");
    assert_eq!(payload, "row 42");

    // A payload-less NOTIFY delivers an empty payload.
    assert_eq!(
        run(&mut b, "NOTIFY orders").await,
        Outcome::Done("NOTIFY".to_owned())
    );
    let (_pid, channel, payload) = next_notification(&mut a).await;
    assert_eq!(channel, "orders");
    assert_eq!(payload, "");

    // After UNLISTEN, A no longer receives — prove it by notifying a second channel A does listen on
    // and checking that arrives next (the un-listened one never does).
    assert_eq!(
        run(&mut a, "UNLISTEN orders").await,
        Outcome::Done("UNLISTEN".to_owned())
    );
    assert_eq!(
        run(&mut a, "LISTEN shipments").await,
        Outcome::Done("LISTEN".to_owned())
    );
    assert_eq!(
        run(&mut b, "NOTIFY orders, 'ignored'").await,
        Outcome::Done("NOTIFY".to_owned())
    );
    assert_eq!(
        run(&mut b, "NOTIFY shipments, 'seen'").await,
        Outcome::Done("NOTIFY".to_owned())
    );
    let (_pid, channel, payload) = next_notification(&mut a).await;
    assert_eq!(
        channel, "shipments",
        "the un-listened `orders` must not arrive"
    );
    assert_eq!(payload, "seen");

    server.abort();
}

#[tokio::test]
async fn notify_is_scoped_per_database_and_self_delivers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    let mut def = connect_as(addr, "nusadb", "nusadb-root")
        .await
        .expect("connect default");
    run(&mut def, "CREATE DATABASE shop").await;

    // A listener on `nusadb`; a notifier on `shop` sends the same channel name.
    let mut a = connect(addr, "nusadb").await.expect("connect a");
    assert_eq!(
        run(&mut a, "LISTEN news").await,
        Outcome::Done("LISTEN".to_owned())
    );
    let mut shop = connect(addr, "shop").await.expect("connect shop");
    assert_eq!(
        run(&mut shop, "NOTIFY news, 'cross-db'").await,
        Outcome::Done("NOTIFY".to_owned())
    );

    // The cross-database notification must NOT reach A. Prove it by having A self-notify on `nusadb`
    // and asserting that (the same-database one) is what arrives next — self-delivery works, and the
    // cross-database notify was correctly filtered out.
    assert_eq!(
        run(&mut a, "NOTIFY news, 'same-db'").await,
        Outcome::Done("NOTIFY".to_owned())
    );
    let (_pid, channel, payload) = next_notification(&mut a).await;
    assert_eq!(channel, "news");
    assert_eq!(
        payload, "same-db",
        "only the same-database (self) notification should arrive"
    );

    server.abort();
}

#[tokio::test]
async fn notify_in_transaction_delivers_on_commit_and_dedups() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    // `l` listens; `c` notifies inside a transaction. A per-test channel name isolates this from the
    // other tests sharing the process-global registry (same database `nusadb`).
    let mut l = connect(addr, "nusadb").await.expect("connect listener");
    assert_eq!(
        run(&mut l, "LISTEN txn_commit").await,
        Outcome::Done("LISTEN".to_owned())
    );
    let mut c = connect(addr, "nusadb").await.expect("connect actor");

    // NOTIFY inside a transaction is accepted (queued) but not yet delivered.
    assert_eq!(
        run(&mut c, "BEGIN").await,
        Outcome::Done("BEGIN".to_owned())
    );
    assert_eq!(
        run(&mut c, "NOTIFY txn_commit, 'a'").await,
        Outcome::Done("NOTIFY".to_owned())
    );
    assert_eq!(
        run(&mut c, "NOTIFY txn_commit, 'a'").await, // identical -> deduped on flush
        Outcome::Done("NOTIFY".to_owned())
    );
    assert_eq!(
        run(&mut c, "NOTIFY txn_commit, 'b'").await,
        Outcome::Done("NOTIFY".to_owned())
    );

    // COMMIT flushes the queued notifications, in order, with the duplicate 'a' collapsed.
    assert_eq!(
        run(&mut c, "COMMIT").await,
        Outcome::Done("COMMIT".to_owned())
    );
    let (_pid, channel, payload) = next_notification(&mut l).await;
    assert_eq!((channel.as_str(), payload.as_str()), ("txn_commit", "a"));
    let (_pid, channel, payload) = next_notification(&mut l).await;
    assert_eq!(
        (channel.as_str(), payload.as_str()),
        ("txn_commit", "b"),
        "the duplicate 'a' must not be delivered a second time before 'b'"
    );

    server.abort();
}

#[tokio::test]
async fn notify_in_transaction_is_discarded_on_rollback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    let mut l = connect(addr, "nusadb").await.expect("connect listener");
    assert_eq!(
        run(&mut l, "LISTEN txn_rollback").await,
        Outcome::Done("LISTEN".to_owned())
    );
    let mut c = connect(addr, "nusadb").await.expect("connect actor");

    // A NOTIFY that is rolled back must never be delivered.
    assert_eq!(
        run(&mut c, "BEGIN").await,
        Outcome::Done("BEGIN".to_owned())
    );
    assert_eq!(
        run(&mut c, "NOTIFY txn_rollback, 'rolled-back'").await,
        Outcome::Done("NOTIFY".to_owned())
    );
    assert_eq!(
        run(&mut c, "ROLLBACK").await,
        Outcome::Done("ROLLBACK".to_owned())
    );

    // Prove the rolled-back notification is gone by sending a sentinel and asserting it arrives first
    // (per-connection delivery is FIFO, so a leaked 'rolled-back' would arrive before 'after').
    assert_eq!(
        run(&mut c, "NOTIFY txn_rollback, 'after'").await,
        Outcome::Done("NOTIFY".to_owned())
    );
    let (_pid, channel, payload) = next_notification(&mut l).await;
    assert_eq!(
        (channel.as_str(), payload.as_str()),
        ("txn_rollback", "after"),
        "the rolled-back notification must not be delivered"
    );

    server.abort();
}

#[tokio::test]
async fn notify_rollback_to_savepoint_discards_only_the_later_ones() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    let mut l = connect(addr, "nusadb").await.expect("connect listener");
    assert_eq!(
        run(&mut l, "LISTEN txn_sp").await,
        Outcome::Done("LISTEN".to_owned())
    );
    let mut c = connect(addr, "nusadb").await.expect("connect actor");

    // NOTIFY before a savepoint survives ROLLBACK TO; one after it is discarded.
    assert_eq!(
        run(&mut c, "BEGIN").await,
        Outcome::Done("BEGIN".to_owned())
    );
    assert_eq!(
        run(&mut c, "NOTIFY txn_sp, 'before-sp'").await,
        Outcome::Done("NOTIFY".to_owned())
    );
    assert_eq!(
        run(&mut c, "SAVEPOINT sp").await,
        Outcome::Done("SAVEPOINT".to_owned())
    );
    assert_eq!(
        run(&mut c, "NOTIFY txn_sp, 'after-sp'").await,
        Outcome::Done("NOTIFY".to_owned())
    );
    assert_eq!(
        run(&mut c, "ROLLBACK TO SAVEPOINT sp").await,
        Outcome::Done("ROLLBACK".to_owned())
    );
    assert_eq!(
        run(&mut c, "NOTIFY txn_sp, 'after-rollback'").await,
        Outcome::Done("NOTIFY".to_owned())
    );
    assert_eq!(
        run(&mut c, "COMMIT").await,
        Outcome::Done("COMMIT".to_owned())
    );

    // Only 'before-sp' and 'after-rollback' survive; 'after-sp' was discarded by ROLLBACK TO.
    let (_pid, _ch, payload) = next_notification(&mut l).await;
    assert_eq!(payload, "before-sp");
    let (_pid, _ch, payload) = next_notification(&mut l).await;
    assert_eq!(
        payload, "after-rollback",
        "'after-sp' must have been discarded by ROLLBACK TO SAVEPOINT"
    );

    server.abort();
}

#[tokio::test]
async fn notify_in_a_failed_transaction_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    let mut c = connect(addr, "nusadb").await.expect("connect");
    assert_eq!(
        run(&mut c, "BEGIN").await,
        Outcome::Done("BEGIN".to_owned())
    );
    // Force the transaction into the aborted state.
    assert!(matches!(
        run(&mut c, "SELECT * FROM does_not_exist").await,
        Outcome::Error(_)
    ));
    // NOTIFY in an aborted transaction is rejected like any other command (25P02), not queued.
    assert_eq!(
        run(&mut c, "NOTIFY txn_failed, 'x'").await,
        Outcome::Error("25P02".to_owned())
    );
    assert_eq!(
        run(&mut c, "ROLLBACK").await,
        Outcome::Done("ROLLBACK".to_owned())
    );

    server.abort();
}

#[tokio::test]
async fn an_aborted_transaction_reports_25p02_for_every_kind_of_statement() {
    // `25P02` is the code a connection pool acts on most sharply: it means the connection is not
    // broken and the statement is not wrong — the transaction is poisoned and nothing but ending it
    // will help. So it has to be what every statement gets while the transaction is in that state,
    // whatever kind of statement it is. One `NOTIFY` case covered this before; a read, a write and a
    // DDL each reach the check by a different path.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    let mut c = connect(addr, "nusadb").await.expect("connect");
    assert_eq!(
        run(&mut c, "CREATE TABLE poisoned (id INT)").await,
        Outcome::Done("CREATE TABLE".to_owned())
    );
    assert_eq!(
        run(&mut c, "BEGIN").await,
        Outcome::Done("BEGIN".to_owned())
    );
    // The statement that poisons it reports its own class — `42P01`, not `25P02`. Getting this
    // backwards would tell a pool to roll back when the query was simply wrong.
    assert_eq!(
        run(&mut c, "SELECT * FROM does_not_exist").await,
        Outcome::Error("42P01".to_owned())
    );
    for sql in [
        "SELECT 1",
        "SELECT * FROM poisoned",
        "INSERT INTO poisoned VALUES (1)",
        "CREATE TABLE later (id INT)",
    ] {
        assert_eq!(
            run(&mut c, sql).await,
            Outcome::Error("25P02".to_owned()),
            "`{sql}` in an aborted transaction must report 25P02 — a pool reads it to decide to \
             roll back rather than to retry the statement"
        );
    }
    // And ending the transaction is what clears it, which is the advice the code carries.
    assert_eq!(
        run(&mut c, "ROLLBACK").await,
        Outcome::Done("ROLLBACK".to_owned())
    );
    assert_eq!(run(&mut c, "SELECT 1").await, Outcome::Rows(1));

    server.abort();
}

#[tokio::test]
async fn transaction_state_codes_are_what_a_wire_client_actually_sees() {
    // `docs/transactions.md` documents class `25` for driver authors, and its rows have to describe
    // the wire, not the error enum. Three of them once did not: `COMMIT`/`ROLLBACK` outside a block
    // and a redundant `BEGIN` were written up as errors when the server treats all three as no-ops,
    // Each row now has a case here, so the documented behaviour is the observed one.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    let mut c = connect(addr, "nusadb").await.expect("connect");

    // Ending a transaction that is not open succeeds — a pool may do it unconditionally.
    assert_eq!(
        run(&mut c, "COMMIT").await,
        Outcome::Done("COMMIT".to_owned())
    );
    assert_eq!(
        run(&mut c, "ROLLBACK").await,
        Outcome::Done("ROLLBACK".to_owned())
    );
    // A savepoint outside a block has no scope to attach to, and that *is* an error.
    assert_eq!(
        run(&mut c, "SAVEPOINT sp").await,
        Outcome::Error("25P01".to_owned())
    );
    // A write in a READ ONLY transaction is refused with `25006`.
    assert_eq!(
        run(&mut c, "BEGIN READ ONLY").await,
        Outcome::Done("BEGIN".to_owned())
    );
    assert_eq!(
        run(&mut c, "CREATE TABLE ro (a INT)").await,
        Outcome::Error("25006".to_owned())
    );
    assert_eq!(
        run(&mut c, "ROLLBACK").await,
        Outcome::Done("ROLLBACK".to_owned())
    );

    assert_eq!(
        run(&mut c, "BEGIN").await,
        Outcome::Done("BEGIN".to_owned())
    );
    // Transactions do not nest: a redundant BEGIN is a no-op, not `25001`.
    assert_eq!(
        run(&mut c, "BEGIN").await,
        Outcome::Done("BEGIN".to_owned())
    );
    assert_eq!(run(&mut c, "SELECT 1").await, Outcome::Rows(1));
    // `25001` is for the one statement that must precede the transaction's first query.
    assert_eq!(
        run(&mut c, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE").await,
        Outcome::Error("25001".to_owned())
    );
    assert_eq!(
        run(&mut c, "ROLLBACK").await,
        Outcome::Done("ROLLBACK".to_owned())
    );

    server.abort();
}

#[tokio::test]
async fn each_kind_of_object_reports_its_own_command_tag() {
    // The `CommandComplete` tag is how a client learns what a statement did — an ORM reads it to
    // decide whether its migration step ran, and a pooler logs it. Six kinds of object used to
    // share two generic results and so announced themselves as `CREATE TABLE` / `DROP TABLE`:
    // creating a view, a type or a domain all claimed to have created a table.
    //
    // Asserted over a real connection because that is the only place the tag exists — the embedded
    // API returns a typed result and never formats one, so no in-process test can see this.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    // Policy DDL is reserved to a superuser, so this one connects as the bootstrap role.
    let mut c = connect_as(addr, "nusadb", "nusadb-root")
        .await
        .expect("connect");
    let cases: &[(&str, &str)] = &[
        ("CREATE TABLE t (id INT)", "CREATE TABLE"),
        ("CREATE VIEW v AS SELECT id FROM t", "CREATE VIEW"),
        (
            "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
            "CREATE MATERIALIZED VIEW",
        ),
        ("CREATE TYPE mood AS ENUM ('ok')", "CREATE TYPE"),
        ("CREATE TYPE addr AS (street TEXT)", "CREATE TYPE"),
        ("CREATE DOMAIN pos AS INT", "CREATE DOMAIN"),
        ("CREATE POLICY p ON t USING (id > 0)", "CREATE POLICY"),
        ("DROP POLICY p ON t", "DROP POLICY"),
        ("DROP DOMAIN pos", "DROP DOMAIN"),
        ("DROP TYPE addr", "DROP TYPE"),
        ("DROP TYPE mood", "DROP TYPE"),
        // A materialized view drop reports its own object (not a plain `DROP VIEW`); the two are
        // separated at execution by whether a backing table exists.
        ("DROP MATERIALIZED VIEW mv", "DROP MATERIALIZED VIEW"),
        ("DROP VIEW v", "DROP VIEW"),
        // The `VACUUM` tag carries no table count.
        ("VACUUM", "VACUUM"),
        ("DROP TABLE t", "DROP TABLE"),
    ];
    let mut wrong = Vec::new();
    for (sql, want) in cases {
        match run(&mut c, sql).await {
            Outcome::Done(tag) if tag == *want => {},
            other => wrong.push(format!("  {sql}\n    got {other:?}, wanted `{want}`")),
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} statements reported the wrong command tag:\n{}",
        wrong.len(),
        cases.len(),
        wrong.join("\n")
    );

    server.abort();
}

#[tokio::test]
async fn a_rename_reports_the_statement_it_was_written_as() {
    // `ALTER INDEX` and `ALTER MATERIALIZED VIEW` may rename a table, and `ALTER TABLE` a view:
    // the tag names the statement as written, whatever the relation turned out to be.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));
    let mut c = connect_as(addr, "nusadb", "nusadb-root")
        .await
        .expect("connect");
    let cases: &[(&str, &str)] = &[
        ("CREATE TABLE t (id INT)", "CREATE TABLE"),
        ("CREATE TABLE u (id INT)", "CREATE TABLE"),
        ("CREATE VIEW v AS SELECT id FROM u", "CREATE VIEW"),
        (
            "CREATE MATERIALIZED VIEW mv AS SELECT id FROM u",
            "CREATE MATERIALIZED VIEW",
        ),
        ("ALTER TABLE t RENAME TO t2", "ALTER TABLE"),
        ("ALTER INDEX t2 RENAME TO t3", "ALTER INDEX"),
        ("ALTER VIEW v RENAME TO v2", "ALTER VIEW"),
        ("ALTER TABLE v2 RENAME TO v3", "ALTER TABLE"),
        (
            "ALTER MATERIALIZED VIEW mv RENAME TO mv2",
            "ALTER MATERIALIZED VIEW",
        ),
        (
            "ALTER MATERIALIZED VIEW IF EXISTS gone RENAME TO gone2",
            "ALTER MATERIALIZED VIEW",
        ),
        ("ALTER INDEX IF EXISTS gone RENAME TO gone2", "ALTER INDEX"),
        (
            "ALTER SEQUENCE IF EXISTS gone RENAME TO gone2",
            "ALTER SEQUENCE",
        ),
        ("ALTER TABLE t3 ENABLE ROW LEVEL SECURITY", "ALTER TABLE"),
        ("CREATE POLICY p ON t3 USING (id > 0)", "CREATE POLICY"),
        ("ALTER POLICY p ON t3 RENAME TO p2", "ALTER POLICY"),
        ("ALTER POLICY p2 ON t3 USING (id > 1)", "ALTER POLICY"),
        ("ALTER POLICY p2 ON t3 WITH CHECK (id > 2)", "ALTER POLICY"),
        ("CREATE ROLE r1", "CREATE ROLE"),
        ("ALTER ROLE r1 RENAME TO r2", "ALTER ROLE"),
        ("ALTER POLICY p2 ON t3 TO r2", "ALTER POLICY"),
        ("ALTER POLICY p2 ON t3 TO r2 USING (id > 3)", "ALTER POLICY"),
    ];
    let mut wrong = Vec::new();
    for (sql, want) in cases {
        match run(&mut c, sql).await {
            Outcome::Done(tag) if tag == *want => {},
            other => wrong.push(format!("  {sql}\n    got {other:?}, wanted `{want}`")),
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} statements reported the wrong command tag:\n{}",
        wrong.len(),
        cases.len(),
        wrong.join("\n")
    );

    server.abort();
}

#[tokio::test]
async fn returning_reports_the_dml_command_tag_not_select() {
    // A statement with RETURNING sends its result rows AND still announces what it did: an
    // `INSERT ... RETURNING` reports `INSERT <n>`, not `SELECT <n>`, so a client reading the
    // affected-row count off the tag is not misled. The count is the number of affected rows.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    let mut c = connect_as(addr, "nusadb", "nusadb-root")
        .await
        .expect("connect");
    let cases: &[(&str, &str)] = &[
        ("CREATE TABLE t (id INT, v TEXT)", "CREATE TABLE"),
        (
            "INSERT INTO t VALUES (1, 'a'), (2, 'b') RETURNING id",
            "INSERT 2",
        ),
        ("UPDATE t SET v = 'x' WHERE id = 1 RETURNING id", "UPDATE 1"),
        ("DELETE FROM t WHERE id = 2 RETURNING id", "DELETE 1"),
        // A plain SELECT still reports SELECT.
        ("SELECT id FROM t", "SELECT 1"),
        ("DROP TABLE t", "DROP TABLE"),
    ];
    let mut wrong = Vec::new();
    for (sql, want) in cases {
        let got = tag_of(&mut c, sql).await;
        if got != *want {
            wrong.push(format!("  {sql}\n    got `{got}`, wanted `{want}`"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} RETURNING statements reported the wrong command tag:\n{}",
        wrong.len(),
        cases.len(),
        wrong.join("\n")
    );

    server.abort();
}

#[tokio::test]
async fn sql_level_prepare_execute_deallocate_work_over_a_connection() {
    // `PREPARE` / `EXECUTE` / `DEALLOCATE` as SQL statements need a place to keep the statement
    // between calls. Each connection holds its own `PreparedStore` (the SQL-level spelling of the
    // extended query protocol's per-connection Parse/Bind store), so a connected client can prepare a
    // parameterized statement once and execute it with different arguments — mirroring the embedded
    // `Session` and matching the reference engine.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(MockCluster::new());
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        Arc::clone(&cluster),
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));

    let mut c = connect(addr, "nusadb").await.expect("connect");
    // PREPARE stores; EXECUTE binds `$1..$n` and runs; the prepared statement is reusable with new
    // arguments; DEALLOCATE discards it, after which EXECUTE reports `26000`.
    assert_eq!(
        run(&mut c, "PREPARE p AS SELECT $1::int + 1 AS r").await,
        Outcome::Done("PREPARE".to_owned())
    );
    assert_eq!(run(&mut c, "EXECUTE p (41)").await, Outcome::Rows(1));
    assert_eq!(run(&mut c, "EXECUTE p (100)").await, Outcome::Rows(1));
    assert_eq!(
        run(&mut c, "EXECUTE p (1, 2)").await,
        Outcome::Error("42883".to_owned()),
        "wrong argument count is rejected"
    );
    assert_eq!(
        run(&mut c, "DEALLOCATE p").await,
        Outcome::Done("DEALLOCATE".to_owned())
    );
    assert_eq!(
        run(&mut c, "EXECUTE p (1)").await,
        Outcome::Error("26000".to_owned()),
        "a deallocated statement no longer exists"
    );

    server.abort();
}

/// A cluster that admits superusers only refuses any other role at startup with `57P03` and its
/// reason, and lets a superuser in, the bootstrap one or one made so.
#[tokio::test]
async fn a_cluster_admitting_superusers_only_refuses_other_roles() {
    let mut cluster = MockCluster::new();
    cluster.superusers_only = Some("only superusers now".to_owned());
    let cluster: Arc<dyn DatabaseCluster> = Arc::new(cluster);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_cluster_with_shutdown(
        listener,
        cluster,
        ServerConfig::default(),
        std::future::pending::<()>(),
    ));
    let mut root = connect_as(addr, "nusadb", "nusadb-root").await.unwrap();
    for sql in ["CREATE ROLE pat LOGIN", "CREATE ROLE sam LOGIN SUPERUSER"] {
        assert!(
            matches!(run(&mut root, sql).await, Outcome::Done(_)),
            "{sql}"
        );
    }
    for user in ["pat", "nobody"] {
        assert_eq!(
            connect_as(addr, "nusadb", user).await.err().as_deref(),
            Some("57P03"),
            "{user}"
        );
    }
    let mut sam = connect_as(addr, "nusadb", "sam").await.unwrap();
    assert_eq!(run(&mut sam, "SELECT 1").await, Outcome::Rows(1));
    server.abort();
}
