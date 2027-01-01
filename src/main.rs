use std::collections::{HashMap, HashSet};
use std::env;
use std::error::Error as StdError;
use std::time::Duration;
use std::vec::Vec;

use serde::{Deserialize, Serialize};
use serde_json;

use teloxide::prelude::*;
use teloxide::types::{ChatId, ThreadId};

// use reqwest::Url;
use reqwest;
use reqwest::header::{ACCEPT, CONTENT_TYPE};

use rust_decimal::Decimal;

use thousands::{digits, Separable, SeparatorPolicy};

use matrix_sdk::{
    config::SyncSettings,
    ruma::events::room::message::{
        MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent,
    },
    Client as MatrixClient, Room, RoomState,
};

use indoc::formatdoc;

use tokio::time;
// use tokio::runtime::Handle;
use tokio_postgres::types::ToSql;
use tokio_postgres::types::Type;
use tokio_postgres::{Client, NoTls};

use chrono;

struct Database {
    client: Client,
}

struct Matrix {}

struct Telegram {}

#[derive(Serialize, Deserialize, Debug)]
#[serde(untagged)]
enum SqlValue {
    Int(i32),
    Bigint(i64),
    Text(String),
    // Date(NaiveDate),
    Numeric(Decimal),
    // Add more types here as needed.
}

// #[derive(Debug, Deserialize)]
// struct DatabaseConfig {
//     hostaddr: String,
//     port: u16,
//     user: String,
//     password: String,
//     dbname: String,
//     matrixuser: String,
//     matrixpassword: String,
//     matrixroom: String,
//     matrixtoken: String,
//     matrixhomeserver: String,
//     slotschedule: u16,
// }

#[derive(Serialize, Deserialize, Debug)]
struct MatrixAuth {
    user_id: String,
    access_token: String,
    home_server: String,
    device_id: String,
}

#[derive(Serialize, Deserialize, Debug)]
struct Blocks {
    epoch_no: i64,
    blocks_forged: i64,
    blocks_expected: i64,
    slots_assigned: i64,
}

#[derive(Serialize, Deserialize, Debug)]
struct Delegator {
    addr_view: String,
}

#[derive(Serialize, Deserialize, Debug)]
struct Address {
    stake_address: String,
    ada_value: Decimal,
    #[serde(default)]
    from_pool: String,
    #[serde(default)]
    to_pool: String,
}

enum DelegationAlert {
    Sent,
    RetryLater,
    TelegramFailed,
}

#[derive(Serialize, Deserialize, Debug)]
struct PoolStake {
    live_stake: Decimal,
}

#[derive(Serialize, Deserialize, Debug)]
struct PoolStats {
    live_stake: Decimal,
    live_saturation: Decimal,
    live_delegator_count: i64,
}

fn row_key<T: ToString>(row: &HashMap<String, T>) -> String {
    let mut pairs: Vec<_> = row.iter().collect();
    pairs.sort_unstable_by(|left, right| left.0.cmp(right.0));
    pairs
        .into_iter()
        .map(|(key, value)| format!("{key}={}", value.to_string()))
        .collect::<Vec<_>>()
        .join("\u{1e}")
}

fn same_rows<T: ToString>(left: &[HashMap<String, T>], right: &[HashMap<String, T>]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let keys: HashSet<String> = left.iter().map(row_key).collect();
    right.iter().all(|row| keys.contains(&row_key(row)))
}

fn changed_rows<T: ToString + Clone>(
    prev: &[HashMap<String, T>],
    cur: &[HashMap<String, T>],
) -> Vec<HashMap<String, T>> {
    let prev_keys: HashSet<String> = prev.iter().map(row_key).collect();
    cur.iter()
        .filter(|row| !prev_keys.contains(&row_key(row)))
        .cloned()
        .collect()
}

fn dropped_rows<T: ToString + Clone>(
    prev: &[HashMap<String, T>],
    cur: &[HashMap<String, T>],
) -> Vec<HashMap<String, T>> {
    let cur_keys: HashSet<String> = cur.iter().map(row_key).collect();
    prev.iter()
        .filter(|row| !cur_keys.contains(&row_key(row)))
        .cloned()
        .collect()
}

fn short_stake(address: &str) -> &str {
    if address.len() >= 10 {
        &address[..10]
    } else {
        address
    }
}

fn format_ada(value: Decimal) -> String {
    let policy = SeparatorPolicy {
        separator: ',',
        groups: &[3],
        digits: digits::ASCII_DECIMAL,
    };
    value.separate_by_policy(policy)
}

fn stake_address_from_row(row: &HashMap<String, String>) -> Option<&str> {
    for key in ["addr_view", "stake_address", "address"] {
        if let Some(value) = row.get(key) {
            if !value.is_empty() {
                return Some(value.as_str());
            }
        }
    }
    if row.len() == 1 {
        return row
            .values()
            .next()
            .map(String::as_str)
            .filter(|value| !value.is_empty());
    }
    row.values()
        .find(|value| value.starts_with("stake"))
        .map(String::as_str)
}

fn address_from_rows(
    rows: &[HashMap<String, SqlValue>],
) -> Result<Option<Address>, Box<dyn StdError>> {
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let serialized = serde_json::to_string(row)?;
    Ok(Some(serde_json::from_str(&serialized)?))
}

fn parse_blocks(row: &HashMap<String, i64>) -> Result<Blocks, Box<dyn StdError>> {
    let serialized = serde_json::to_string(row)?;
    Ok(serde_json::from_str(&serialized)?)
}

fn parse_pool_stake(row: &HashMap<String, Decimal>) -> Result<PoolStake, Box<dyn StdError>> {
    let serialized = serde_json::to_string(row)?;
    Ok(serde_json::from_str(&serialized)?)
}

fn is_connection_failure(err: &(dyn StdError + 'static)) -> bool {
    let mut current = Some(err);
    while let Some(source) = current {
        if source
            .downcast_ref::<tokio_postgres::Error>()
            .is_some_and(|pg| pg.is_closed())
        {
            return true;
        }
        let text = source.to_string().to_ascii_lowercase();
        if text.contains("timed out") || text.contains("connection") || text.contains("closed") {
            return true;
        }
        current = source.source();
    }
    false
}

async fn report_delegation(
    db: &Database,
    address: &str,
    departing: bool,
) -> Result<DelegationAlert, Box<dyn StdError>> {
    let rows = db.fetch_address_value(address).await?;
    let details = match address_from_rows(&rows) {
        Ok(Some(details)) => details,
        Ok(None) => {
            eprintln!("no address data for {address}; will retry");
            return Ok(DelegationAlert::RetryLater);
        }
        Err(err) => {
            eprintln!("address data for {address} could not be read: {err}");
            return Ok(DelegationAlert::RetryLater);
        }
    };

    let ada = format_ada(details.ada_value);
    let short = short_stake(&details.stake_address);
    let to_pool = if details.to_pool.is_empty() {
        "none"
    } else {
        details.to_pool.as_str()
    };
    let message = if departing {
        formatdoc!(
            r#"
            ❌   {} ₳  Delegation Departing   🙏
                ▫️  Stake Address  {}
                ▫️  To  {}"#,
            ada,
            short,
            to_pool
        )
    } else if !details.from_pool.is_empty() {
        formatdoc!(
            r#"
            ✅   {} ₳  Delegation Arriving   👏 
                ▫️  Stake Address  {}
                ▫️  From  {}"#,
            ada,
            short,
            details.from_pool
        )
    } else {
        formatdoc!(
            r#"
            ✅   {} ₳  Delegation Arriving   👏 
                ▫️  Stake Address  {}"#,
            ada,
            short
        )
    };

    match Telegram::message(&message).await {
        Ok(()) => {
            println!(
                " -- {} send message complete",
                if departing {
                    "New departures"
                } else {
                    "New arrivals"
                }
            );
            Ok(DelegationAlert::Sent)
        }
        Err(err) => {
            eprintln!("telegram send failed: {err}");
            Ok(DelegationAlert::TelegramFailed)
        }
    }
}

fn store_block_epoch(prev: &mut Vec<HashMap<String, i64>>, row: &HashMap<String, i64>) {
    if let Some(epoch) = row.get("epoch_no") {
        if let Some(existing) = prev
            .iter_mut()
            .find(|stored| stored.get("epoch_no") == Some(epoch))
        {
            *existing = row.clone();
            return;
        }
    }
    prev.push(row.clone());
}

fn remove_delegator_row(prev: &mut Vec<HashMap<String, String>>, row: &HashMap<String, String>) {
    let key = row_key(row);
    prev.retain(|stored| row_key(stored) != key);
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn StdError>> {
    if env::var("TOKIO_CONSOLE").ok().as_deref() == Some("1") {
        console_subscriber::ConsoleLayer::builder()
            .retention(Duration::from_secs(60))
            .server_addr(([0, 0, 0, 0], 6669))
            .init();
        println!("tokio console listening on 0.0.0.0:6669");
    }

    for key in ["TELEGRAM_CHAT_ID", "TELEGRAM_THREAD_ID", "TELEGRAM_TOKEN"] {
        if env::var(key).is_err() {
            return Err(format!("{key} is not set").into());
        }
    }

    if env::var("MATRIX_SYNC").ok().as_deref() != Some("0") {
        tokio::task::spawn(async {
            let (Ok(matrix_homeserver), Ok(matrix_user), Ok(matrix_password)) = (
                env::var("MATRIX_HOMESERVER"),
                env::var("MATRIX_USER"),
                env::var("MATRIX_PASSWORD"),
            ) else {
                eprintln!("matrix sync skipped: MATRIX_HOMESERVER, MATRIX_USER, or MATRIX_PASSWORD is not set");
                return;
            };

            if let Err(err) =
                Matrix::login_and_sync(matrix_homeserver, &matrix_user, &matrix_password).await
            {
                eprintln!("matrix sync stopped: {err}");
            }
        });
    }

    //env::set_var("RUST_BACKTRACE", "full");

    //env_logger::init();

    let mut prevforged: Option<Vec<HashMap<String, i64>>> = None;
    let mut prevdelegators: Option<Vec<HashMap<String, String>>> = None;
    let mut prevpoolstake: Option<Vec<HashMap<String, Decimal>>> = None;

    let mut db = loop {
        match Database::connect().await {
            Ok(db) => break db,
            Err(err) => {
                let message = err.to_string();
                if message.contains("not set") {
                    return Err(err);
                }
                eprintln!("postgres connect failed: {message}");
                time::sleep(Duration::from_secs(15)).await;
            }
        }
    };

    let mut interval_60 = time::interval(Duration::from_secs(60));
    interval_60.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

    loop {
        interval_60.tick().await;

        if db.is_closed() && !reconnect(&mut db).await {
            continue;
        }

        match blocks(&db, &mut prevforged).await {
            Ok(()) => {}
            Err(err) => {
                eprintln!("blocks check failed: {err}");
                if is_connection_failure(err.as_ref()) && !reconnect(&mut db).await {
                    continue;
                }
            }
        }

        match delegators(&db, &mut prevdelegators).await {
            Ok(()) => {}
            Err(err) => {
                eprintln!("delegators check failed: {err}");
                if is_connection_failure(err.as_ref()) && !reconnect(&mut db).await {
                    continue;
                }
            }
        }

        match stake(&db, &mut prevpoolstake).await {
            Ok(()) => {}
            Err(err) => {
                eprintln!("stake check failed: {err}");
                if is_connection_failure(err.as_ref()) && !reconnect(&mut db).await {
                    continue;
                }
            }
        }
    }
}

async fn reconnect(db: &mut Database) -> bool {
    match Database::connect().await {
        Ok(next) => {
            *db = next;
            true
        }
        Err(err) => {
            eprintln!("postgres reconnect failed: {err}");
            false
        }
    }
}

async fn blocks(
    db: &Database,
    prevforged: &mut Option<Vec<HashMap<String, i64>>>,
) -> Result<(), Box<dyn StdError>> {
    let curforged = db
        .fetch_block_data("Select * from balance.bot_blocks_forged")
        .await?;

    let Some(prev) = prevforged.as_ref() else {
        if curforged.is_empty() {
            eprintln!("startup block query returned no rows; will retry");
        } else {
            *prevforged = Some(curforged);
            println!("Startup block forge data loaded");
        }
        return Ok(());
    };

    if let Some(row) = curforged.first() {
        if let Ok(parsed) = parse_blocks(row) {
            println!(
                "Checking for block forge updates {} {:?}",
                parsed.slots_assigned,
                chrono::offset::Local::now()
            );
        }
    }

    if curforged.is_empty() {
        eprintln!("block query returned no rows; keeping previous snapshot");
        return Ok(());
    }

    let blockdiff = changed_rows(prev, &curforged);
    if blockdiff.is_empty() {
        println!(" -- No new block or slot data");
        println!("Task - Forged Blocks Complete");
        return Ok(());
    }

    println!(" -- New block or slot data!  Sending message....");
    let mut pending = false;
    for row in &blockdiff {
        let Ok(parsed) = parse_blocks(row) else {
            eprintln!("block row could not be formatted; skipping alert");
            pending = true;
            continue;
        };
        let blockmsg = format!(
            "⚒️   {} / {} / {}  - Epoch  {}",
            parsed.blocks_forged, parsed.blocks_expected, parsed.slots_assigned, parsed.epoch_no
        );
        if let Err(err) = Telegram::message(&blockmsg).await {
            eprintln!("telegram send failed: {err}");
            println!("Task - Forged Blocks Complete");
            return Ok(());
        }
        if let Some(prev) = prevforged.as_mut() {
            store_block_epoch(prev, row);
        }
    }

    if !pending {
        *prevforged = Some(curforged);
    }
    println!("Task - Forged Blocks Complete");
    Ok(())
}

async fn delegators(
    db: &Database,
    prevdelegators: &mut Option<Vec<HashMap<String, String>>>,
) -> Result<(), Box<dyn StdError>> {
    let curdelegators = db
        .fetch_delegator_data("Select * from balance.bot_delegator_list")
        .await?;

    if prevdelegators.is_none() {
        if curdelegators.is_empty() {
            eprintln!("startup delegator query returned no rows; will retry");
        } else {
            *prevdelegators = Some(curdelegators);
            println!("Startup delegator data loaded");
        }
        return Ok(());
    }

    let (departures, arrivals) = {
        let Some(prev) = prevdelegators.as_ref() else {
            return Ok(());
        };

        if curdelegators.is_empty() && !prev.is_empty() {
            eprintln!("delegator list came back empty; keeping previous snapshot");
            return Ok(());
        }

        println!("Checking for delegator updates");
        (
            dropped_rows(prev, &curdelegators),
            changed_rows(prev, &curdelegators),
        )
    };
    let mut pending = false;

    if departures.is_empty() {
        println!(" -- No departures found");
    } else {
        println!(" -- New departures found....processing");
        for row in &departures {
            let Some(address) = stake_address_from_row(row) else {
                eprintln!(
                    "departure row missing stake address (columns: {:?})",
                    row.keys().collect::<Vec<_>>()
                );
                pending = true;
                continue;
            };
            match report_delegation(db, address, true).await {
                Ok(DelegationAlert::Sent) => {
                    if let Some(prev) = prevdelegators.as_mut() {
                        remove_delegator_row(prev, row);
                    }
                }
                Ok(DelegationAlert::RetryLater) => {
                    pending = true;
                }
                Ok(DelegationAlert::TelegramFailed) => {
                    eprintln!("delegator alert failed; will retry on the next check");
                    println!("Task - Delegators Complete");
                    return Ok(());
                }
                Err(err) => {
                    if is_connection_failure(err.as_ref()) {
                        return Err(err);
                    }
                    eprintln!("address lookup failed for {address}: {err}");
                    pending = true;
                }
            }
        }
    }

    if arrivals.is_empty() {
        println!(" -- No arrivals found");
    } else {
        println!(" -- New arrivals found....processing");
        for row in &arrivals {
            let Some(address) = stake_address_from_row(row) else {
                eprintln!(
                    "arrival row missing stake address (columns: {:?})",
                    row.keys().collect::<Vec<_>>()
                );
                pending = true;
                continue;
            };
            match report_delegation(db, address, false).await {
                Ok(DelegationAlert::Sent) => {
                    if let Some(prev) = prevdelegators.as_mut() {
                        prev.push(row.clone());
                    }
                }
                Ok(DelegationAlert::RetryLater) => {
                    pending = true;
                }
                Ok(DelegationAlert::TelegramFailed) => {
                    eprintln!("delegator alert failed; will retry on the next check");
                    println!("Task - Delegators Complete");
                    return Ok(());
                }
                Err(err) => {
                    if is_connection_failure(err.as_ref()) {
                        return Err(err);
                    }
                    eprintln!("address lookup failed for {address}: {err}");
                    pending = true;
                }
            }
        }
    }

    if pending {
        eprintln!("delegator alert still pending; will retry on the next check");
    } else {
        *prevdelegators = Some(curdelegators);
    }
    println!("Task - Delegators Complete");
    Ok(())
}

async fn stake(
    db: &Database,
    prevpoolstake: &mut Option<Vec<HashMap<String, Decimal>>>,
) -> Result<(), Box<dyn StdError>> {
    let curpoolstake = db
        .fetch_poolstake_data("Select * From balance.bot_live_stake")
        .await?;

    let Some(prev) = prevpoolstake.as_ref() else {
        if curpoolstake.is_empty() {
            eprintln!("startup pool stake query returned no rows; will retry");
        } else {
            *prevpoolstake = Some(curpoolstake);
            println!("Startup pool stake data loaded");
        }
        return Ok(());
    };

    println!("Checking for pool stake updates");

    if curpoolstake.is_empty() {
        eprintln!("pool stake query returned no rows; keeping previous snapshot");
        println!("Task - Pool Stake Complete");
        return Ok(());
    }

    if same_rows(prev, &curpoolstake) {
        println!(" -- No live stake updates found");
        println!("Task - Pool Stake Complete");
        return Ok(());
    }

    println!(" -- Pool stake updates found....processing");
    let (Some(previous), Some(current)) = (prev.first(), curpoolstake.first()) else {
        eprintln!("pool stake snapshot missing a row; keeping previous snapshot");
        println!("Task - Pool Stake Complete");
        return Ok(());
    };
    let (Ok(previous), Ok(current)) = (parse_pool_stake(previous), parse_pool_stake(current))
    else {
        eprintln!("pool stake row could not be read; keeping previous snapshot");
        println!("Task - Pool Stake Complete");
        return Ok(());
    };

    let diff = current.live_stake - previous.live_stake;
    let negativebuffer = Decimal::new(-10000000, 2);
    let positivebuffer = Decimal::new(10000000, 2);

    let stakemsg = if diff < negativebuffer {
        Some(format!("❌   Live Stake   ⬇️   {} ₳", format_ada(diff)))
    } else if diff > positivebuffer {
        Some(format!("✅   Live Stake   ⬆️   {} ₳", format_ada(diff)))
    } else {
        println!(" -- Pool stake delta inside buffer....waiting");
        println!("Task - Pool Stake Complete");
        return Ok(());
    };

    if let Some(stakemsg) = stakemsg {
        if let Err(err) = Telegram::message(&stakemsg).await {
            eprintln!("telegram send failed: {err}");
            println!("Task - Pool Stake Complete");
            return Ok(());
        }
        *prevpoolstake = Some(curpoolstake);
    }

    println!("Task - Pool Stake Complete");
    Ok(())
}

impl Database {
    fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    async fn connect() -> Result<Self, Box<dyn StdError>> {
        let host_address = env::var("HOST_ADDRESS").map_err(|_| "HOST_ADDRESS is not set")?;
        let port = env::var("PORT").map_err(|_| "PORT is not set")?;
        let user = env::var("USER").map_err(|_| "USER is not set")?;
        let password = env::var("PASSWORD").map_err(|_| "PASSWORD is not set")?;
        let db_name = env::var("DB_NAME").map_err(|_| "DB_NAME is not set")?;

        let connect_params = format!(
            "host={} port={} user={} password={} dbname={} options='-c statement_timeout=15000'",
            host_address, port, user, password, db_name
        );

        let connect = tokio_postgres::connect(&connect_params, NoTls);
        let (client, connection) =
            match tokio::time::timeout(Duration::from_secs(15), connect).await {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => return Err("postgres connect timed out".into()),
            };

        tokio::spawn(async move {
            if let Err(err) = connection.await {
                eprintln!("postgres connection closed: {err}");
            }
        });

        println!("postgres connected");
        Ok(Self { client })
    }

    async fn timed_query(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<tokio_postgres::Row>, Box<dyn StdError>> {
        match tokio::time::timeout(Duration::from_secs(20), self.client.query(sql, params)).await {
            Ok(Ok(rows)) => Ok(rows),
            Ok(Err(err)) => Err(err.into()),
            Err(_) => Err("postgres query timed out".into()),
        }
    }

    async fn fetch_block_data(
        &self,
        query: &str,
    ) -> Result<Vec<HashMap<String, i64>>, Box<dyn StdError>> {
        let rows = self.timed_query(query, &[]).await?;
        let mut data = Vec::new();
        for row in rows.iter() {
            let mut row_map = HashMap::new();
            for column in row.columns() {
                let column_name = column.name();
                let value = if *column.type_() == Type::INT8 {
                    row.try_get::<_, i64>(column_name).ok()
                } else if *column.type_() == Type::INT4 {
                    row.try_get::<_, i32>(column_name)
                        .ok()
                        .map(|value| i64::from(value))
                } else {
                    None
                };
                if let Some(value) = value {
                    row_map.insert(column_name.to_string(), value);
                }
            }
            if !row_map.is_empty() {
                data.push(row_map);
            }
        }
        Ok(data)
    }

    async fn fetch_delegator_data(
        &self,
        query: &str,
    ) -> Result<Vec<HashMap<String, String>>, Box<dyn StdError>> {
        let rows = self.timed_query(query, &[]).await?;
        let mut data = Vec::new();
        for row in rows.iter() {
            let mut row_map = HashMap::new();
            for column in row.columns() {
                let column_name = column.name();
                let column_type = column.type_();
                let value = if *column_type == Type::TEXT || *column_type == Type::VARCHAR {
                    row.try_get::<_, String>(column_name).ok()
                } else if *column_type == Type::INT8 {
                    row.try_get::<_, i64>(column_name)
                        .ok()
                        .map(|value| value.to_string())
                } else if *column_type == Type::INT4 {
                    row.try_get::<_, i32>(column_name)
                        .ok()
                        .map(|value| value.to_string())
                } else {
                    None
                };
                if let Some(value) = value {
                    row_map.insert(column_name.to_string(), value);
                }
            }
            if !row_map.is_empty() {
                data.push(row_map);
            }
        }
        Ok(data)
    }

    async fn fetch_address_value(
        &self,
        address: &str,
    ) -> Result<Vec<HashMap<String, SqlValue>>, Box<dyn StdError>> {
        let address = address.to_string();
        let params: [&(dyn ToSql + Sync); 1] = [&address];
        let rows = self
            .timed_query("SELECT * FROM balance.bot_address_value($1)", &params)
            .await?;
        Ok(map_sql_rows(&rows))
    }

    async fn fetch_address_data(
        &self,
        query: &str,
    ) -> Result<Vec<HashMap<String, SqlValue>>, Box<dyn StdError>> {
        let rows = self.timed_query(query, &[]).await?;
        Ok(map_sql_rows(&rows))
    }

    async fn fetch_poolstake_data(
        &self,
        query: &str,
    ) -> Result<Vec<HashMap<String, Decimal>>, Box<dyn StdError>> {
        let rows = self.timed_query(query, &[]).await?;
        let mut data = Vec::new();
        for row in rows.iter() {
            let mut row_map = HashMap::new();
            for column in row.columns() {
                let column_name = column.name();
                let column_type = column.type_();
                let value = if *column_type == Type::NUMERIC {
                    row.try_get::<_, Decimal>(column_name).ok()
                } else if *column_type == Type::INT8 {
                    row.try_get::<_, i64>(column_name).ok().map(Decimal::from)
                } else if *column_type == Type::INT4 {
                    row.try_get::<_, i32>(column_name).ok().map(Decimal::from)
                } else {
                    None
                };
                if let Some(value) = value {
                    row_map.insert(column_name.to_string(), value);
                }
            }
            if !row_map.is_empty() {
                data.push(row_map);
            }
        }
        Ok(data)
    }
}

fn map_sql_rows(rows: &[tokio_postgres::Row]) -> Vec<HashMap<String, SqlValue>> {
    let mut data = Vec::new();
    for row in rows {
        let mut row_map = HashMap::new();
        for column in row.columns() {
            let column_name = column.name();
            let column_type = column.type_();
            let value = if *column_type == Type::INT4 {
                row.try_get::<_, i32>(column_name).ok().map(SqlValue::Int)
            } else if *column_type == Type::TEXT || *column_type == Type::VARCHAR {
                row.try_get::<_, String>(column_name)
                    .ok()
                    .map(SqlValue::Text)
            } else if *column_type == Type::INT8 {
                row.try_get::<_, i64>(column_name)
                    .ok()
                    .map(SqlValue::Bigint)
            } else if *column_type == Type::NUMERIC {
                row.try_get::<_, Decimal>(column_name)
                    .ok()
                    .map(SqlValue::Numeric)
            } else {
                None
            };
            if let Some(value) = value {
                row_map.insert(column_name.to_string(), value);
            }
        }
        if !row_map.is_empty() {
            data.push(row_map);
        }
    }
    data
}

impl Telegram {
    async fn message(query: &str) -> Result<(), Box<dyn StdError>> {
        let telegram_chat_id = env::var("TELEGRAM_CHAT_ID")?;
        let telegram_thread_id = env::var("TELEGRAM_THREAD_ID")?;
        let telegram_token = env::var("TELEGRAM_TOKEN")?;

        let telegram_chat_id_int: i64 = telegram_chat_id.parse::<i64>()?;
        let telegram_thread_id_int: i32 = telegram_thread_id.parse::<i32>()?;

        let bot = Bot::new(telegram_token);
        let chat_id = ChatId(telegram_chat_id_int);
        let thread_id = ThreadId(teloxide::types::MessageId(telegram_thread_id_int));

        match tokio::time::timeout(
            Duration::from_secs(30),
            bot.send_message(chat_id, query)
                .message_thread_id(thread_id),
        )
        .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => Err(format!("telegram send failed: {err}").into()),
            Err(_) => Err("telegram send timed out".into()),
        }
    }
}

impl Matrix {
    // async fn new() -> Result<MatrixAuth, Box<dyn StdError>> {

    //     let matrix_user = env::var("MATRIX_USER").expect("Error: MATRIX_USER not found");
    //     let matrix_password = env::var("MATRIX_PASSWORD").expect("Error: MATRIX_PASSWORD not found");

    //     let mut map = HashMap::new();
    //     map.insert("type", "m.login.password");
    //     map.insert("user", &matrix_user);
    //     map.insert("password", &matrix_password);
    //     map.insert("device_id", "balance_bot_service");

    //     let client = reqwest::Client::new();
    //     let response = client
    //         .post("https://matrix.forum.balanceanalytics.io/_matrix/client/r0/login")
    //         .header(CONTENT_TYPE, "application/json")
    //         .header(ACCEPT, "application/json")
    //         .json(&map)
    //         .send()
    //         .await
    //         .unwrap();

    //         let authdata: MatrixAuth = response.json::<MatrixAuth>().await?;
    //         println!("Matrix Access Token {}", authdata.access_token);

    //     Ok(authdata)
    // }

    async fn message(query: &str) -> Result<(), Box<dyn StdError>> {
        let matrix_room = env::var("MATRIX_ROOM")?;
        let matrix_token = env::var("MATRIX_TOKEN")?;

        let url: String = format!("https://matrix.forum.balanceanalytics.io/_matrix/client/r0/rooms/{}/send/m.room.message?access_token={}", matrix_room, matrix_token);

        let mut map = HashMap::new();
        map.insert("msgtype", "m.text");
        map.insert("body", query);

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .build()?;
        client
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .json(&map)
            .send()
            .await?;

        Ok(())
    }

    async fn login_and_sync(
        homeserver_url: String,
        username: &str,
        password: &str,
    ) -> anyhow::Result<()> {
        let client = MatrixClient::builder()
            .homeserver_url(homeserver_url)
            .build()
            .await?;

        client
            .matrix_auth()
            .login_username(username, password)
            .initial_device_display_name("getting started bot")
            .await?;

        println!("logged in as {username}");

        let sync_token = client.sync_once(SyncSettings::default()).await?.next_batch;

        client.add_event_handler(Matrix::on_room_message);

        let settings = SyncSettings::default().token(sync_token);

        client.sync(settings).await?;

        Ok(())
    }

    async fn on_room_message(event: OriginalSyncRoomMessageEvent, room: Room) {
        if room.state() != RoomState::Joined {
            return;
        }
        let MessageType::Text(text_content) = event.content.msgtype else {
            return;
        };

        if text_content.body.contains("!party") {
            let content = RoomMessageEventContent::text_plain("🎉🎊🥳 let's PARTY!! 🥳🎊🎉");

            // println!("sending");

            if let Err(err) = room.send(content).await {
                eprintln!("matrix send failed: {err}");
            }
        }

        if text_content.body.contains("!boo") {
            let content = RoomMessageEventContent::text_plain("👻  Booooo!!  👻");

            if let Err(err) = room.send(content).await {
                eprintln!("matrix send failed: {err}");
            }

            // println!("message sent");
        }

        if text_content.body.contains("!status") {
            let Ok(db) = Database::connect().await else {
                eprintln!("!status database connection failed");
                return;
            };

            let Ok(poolstatsdata) = db
                .fetch_address_data("Select * From balance.bot_pool_stats")
                .await
            else {
                eprintln!("!status query failed");
                return;
            };

            let Ok(serialized) = serde_json::to_string(&poolstatsdata) else {
                eprintln!("!status result could not be encoded");
                return;
            };
            let Ok(deserialized) = serde_json::from_str::<Vec<PoolStats>>(&serialized) else {
                eprintln!("!status result could not be parsed");
                return;
            };
            let Some(stats) = deserialized.first() else {
                eprintln!("!status returned no rows");
                return;
            };

            let live_stake = format_ada(stats.live_stake);
            let live_saturation = format_ada(stats.live_saturation);
            let live_delegator_count = stats.live_delegator_count;

            let poolstatsmsg: String = formatdoc!(
                r#"
            ⚖️    BALNC Pool Statistics   🧐
                ▫️  Stake            {} ₳
                ▫️  Saturation    {} %
                ▫️  Delegates     {}"#,
                live_stake,
                live_saturation,
                live_delegator_count
            );

            let content = RoomMessageEventContent::text_plain(&poolstatsmsg);

            // println!("sending");

            if let Err(err) = room.send(content).await {
                eprintln!("matrix send failed: {err}");
            }

            // println!("message sent");
        }
    }
}
