//! Additive WebSocket history. The upgrade exchange is the connection key.
use super::{ExchangeId, Project, ProjectError, ProjectReader};
use crate::websocket::{Direction, Opcode, StoredMessage, WsConnection, WsContext, WsMessage};
use rusqlite::{Connection, params};

pub(super) fn ensure_table(conn: &Connection, path: &std::path::Path) -> Result<(), ProjectError> {
    conn.execute_batch("
        CREATE TABLE IF NOT EXISTS websocket_connections (
            exchange_id INTEGER PRIMARY KEY REFERENCES exchanges(id),
            path TEXT NOT NULL, opened_ms INTEGER NOT NULL, closed_ms INTEGER
        ) STRICT;
        CREATE TABLE IF NOT EXISTS websocket_messages (
            id INTEGER PRIMARY KEY, exchange_id INTEGER NOT NULL REFERENCES websocket_connections(exchange_id),
            at_ms INTEGER NOT NULL, outbound INTEGER NOT NULL, opcode INTEGER NOT NULL,
            payload BLOB NOT NULL, length INTEGER GENERATED ALWAYS AS (length(payload)) STORED,
            original_opcode INTEGER, original BLOB, edited INTEGER GENERATED ALWAYS AS (original IS NOT NULL) STORED,
            dropped INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX IF NOT EXISTS websocket_by_connection ON websocket_messages(exchange_id,id);
        UPDATE websocket_connections SET closed_ms=coalesce(
          (SELECT max(at_ms) FROM websocket_messages m WHERE m.exchange_id=websocket_connections.exchange_id),opened_ms)
          WHERE closed_ms IS NULL;
    ").map_err(|e|ProjectError::sqlite(path,e))
}

impl Project {
    pub(crate) fn begin_websocket(&self, ctx: &WsContext, at: i64) -> Result<(), ProjectError> {
        self.conn
            .execute(
                "INSERT INTO websocket_connections(exchange_id,path,opened_ms) VALUES(?,?,?)",
                params![ctx.exchange_id.as_i64(), ctx.path, at],
            )
            .map_err(|e| ProjectError::sqlite(&self.info.path, e))?;
        Ok(())
    }
    pub(crate) fn end_websocket(&self, id: ExchangeId, at: i64) -> Result<(), ProjectError> {
        self.conn
            .execute(
                "UPDATE websocket_connections SET closed_ms=? WHERE exchange_id=?",
                params![at, id.as_i64()],
            )
            .map_err(|e| ProjectError::sqlite(&self.info.path, e))?;
        Ok(())
    }
    pub(crate) fn append_websocket(&self, row: StoredMessage) -> Result<i64, ProjectError> {
        self.conn.execute("INSERT INTO websocket_messages(exchange_id,at_ms,outbound,opcode,payload,original_opcode,original,dropped)
            VALUES(?,?,?,?,?,?,?,?)",params![row.exchange_id.as_i64(),row.at_ms,row.direction==Direction::ToServer,row.message.opcode as u8,row.message.payload,
            row.original.as_ref().map(|m|m.opcode as u8),row.original.map(|m|m.payload),row.dropped])
            .map_err(|e|ProjectError::sqlite(&self.info.path,e))?;
        Ok(self.conn.last_insert_rowid())
    }
}

fn opcode(value: u8) -> rusqlite::Result<Opcode> {
    Opcode::decode(value).ok_or(rusqlite::Error::IntegralValueOutOfRange(
        3,
        i64::from(value),
    ))
}

impl ProjectReader {
    /// Newest first. Pass the last exchange ID to read the next page.
    pub fn websocket_connections(
        &self,
        before: Option<ExchangeId>,
        limit: usize,
    ) -> Result<Vec<WsConnection>, ProjectError> {
        let sql = |e| ProjectError::sqlite(&self.info.path, e);
        let mut stmt=self.conn.prepare("SELECT c.exchange_id,e.authority,c.path,e.scheme,e.status_code,e.source,c.opened_ms,c.closed_ms,
            (SELECT count(*) FROM websocket_messages m WHERE m.exchange_id=c.exchange_id)
            FROM websocket_connections c JOIN exchanges e ON e.id=c.exchange_id
            WHERE c.exchange_id<=? ORDER BY c.exchange_id DESC LIMIT ?").map_err(sql)?;
        stmt.query_map(
            params![
                before.map_or(i64::MAX, ExchangeId::as_i64),
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |row| {
                Ok(WsConnection {
                    context: WsContext {
                        exchange_id: ExchangeId::from_i64(row.get(0)?),
                        authority: row.get(1)?,
                        path: row.get(2)?,
                        tls: row.get::<_, String>(3)? == "https",
                    },
                    status: row.get(4)?,
                    source: row.get(5)?,
                    opened_ms: row.get(6)?,
                    closed_ms: row.get(7)?,
                    message_count: row.get::<_, i64>(8)? as usize,
                })
            },
        )
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)
    }

    /// Reassembled messages in commit order, after the optional cursor.
    pub fn websocket_messages(
        &self,
        exchange_id: ExchangeId,
        after: Option<i64>,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, ProjectError> {
        let sql = |e| ProjectError::sqlite(&self.info.path, e);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id,at_ms,outbound,opcode,payload,original_opcode,original,dropped
            FROM websocket_messages WHERE exchange_id=? AND id>? ORDER BY id LIMIT ?",
            )
            .map_err(sql)?;
        stmt.query_map(
            params![
                exchange_id.as_i64(),
                after.unwrap_or(0),
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |row| {
                Ok(StoredMessage {
                    id: row.get(0)?,
                    exchange_id,
                    at_ms: row.get(1)?,
                    direction: if row.get(2)? {
                        Direction::ToServer
                    } else {
                        Direction::ToClient
                    },
                    message: WsMessage {
                        opcode: opcode(row.get(3)?)?,
                        payload: row.get(4)?,
                    },
                    original: match row.get::<_, Option<u8>>(5)? {
                        Some(op) => Some(WsMessage {
                            opcode: opcode(op)?,
                            payload: row.get(6)?,
                        }),
                        None => None,
                    },
                    dropped: row.get(7)?,
                })
            },
        )
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)
    }
}
