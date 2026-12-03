"""Durable model-attempt ownership and raw usage reconciliation with LiteLLM.

The v2 schema is installed separately. It never reads, migrates, or rewrites
historical monetary ledgers. Databases containing a v1 ledger are refused, even
if its owner is no longer live. No provider key, prompt, or monetary value is stored.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import re
from contextlib import asynccontextmanager

from ..journal import encode

TRANSACTION_SECONDS = 6


class AdmissionExceeded(RuntimeError):
    pass


class AccountingUnavailable(RuntimeError):
    pass


EVIDENCE_SCHEMA = "openswarm.model-usage.v2"
DATABASE_SCHEMA = "openswarm_usage_v2"
LEGACY_SCHEMA_QUERY = (
    "SELECT 1 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n "
    "ON n.oid=c.relnamespace WHERE n.nspname IN ('openswarm','public') "
    "AND c.relname='openswarm_model_runs' LIMIT 1"
)

SCHEMA = f"""
DO $openswarm_usage$ BEGIN
    IF EXISTS ({LEGACY_SCHEMA_QUERY}) THEN
        RAISE EXCEPTION 'legacy model ledger exists; v2 requires a fresh model database';
    END IF;
END $openswarm_usage$;
CREATE SCHEMA IF NOT EXISTS openswarm_usage_v2;
CREATE TABLE IF NOT EXISTS openswarm_usage_v2.openswarm_model_runs (
    run_id text PRIMARY KEY, config_hash text NOT NULL,
    max_attempts integer NOT NULL CHECK (max_attempts > 0),
    blocked boolean NOT NULL DEFAULT false
);
CREATE TABLE IF NOT EXISTS openswarm_usage_v2.openswarm_model_agents (
    run_id text REFERENCES openswarm_usage_v2.openswarm_model_runs, agent text NOT NULL,
    max_attempts integer NOT NULL CHECK (max_attempts > 0), PRIMARY KEY (run_id, agent)
);
CREATE TABLE IF NOT EXISTS openswarm_usage_v2.openswarm_model_attempts (
    attempt_id text PRIMARY KEY, run_id text NOT NULL, agent text NOT NULL,
    state text NOT NULL CHECK (state IN ('admitted', 'forwarded', 'response', 'terminal')),
    key_hash text NOT NULL, policy_hash text NOT NULL, body_hash text NOT NULL,
    observation jsonb, proxy_records jsonb, reason text, kind text,
    FOREIGN KEY (run_id, agent) REFERENCES openswarm_usage_v2.openswarm_model_agents
);
CREATE TABLE IF NOT EXISTS openswarm_usage_v2.openswarm_model_events (
    seq bigserial PRIMARY KEY, run_id text NOT NULL REFERENCES openswarm_usage_v2.openswarm_model_runs,
    attempt_id text NOT NULL REFERENCES openswarm_usage_v2.openswarm_model_attempts,
    kind text NOT NULL, data jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX IF NOT EXISTS openswarm_model_events_run
    ON openswarm_usage_v2.openswarm_model_events(run_id, seq);
"""


def usage_matches(observation: dict, records: list) -> bool:
    """One successful native record must agree with a complete, bounded response.

    Identity joins use the host-minted attempt ID and key hash in the database
    query. Missing, contradictory, or malformed usage is never known zero usage.
    """
    if (type(observation) is not dict or observation.get("complete") is not True
            or observation.get("bounded") is not True or type(observation.get("status")) is not int
            or observation["status"] != 200
            or type(records) is not list or len(records) != 1 or type(records[0]) is not dict):
        return False
    usage, record = observation.get("usage"), records[0]
    if (type(usage) is not dict or record.get("status") != "success"
            or type(observation.get("model")) is not str
            or record.get("model") != observation["model"]):
        return False
    for native, response in (("prompt_tokens", "input_tokens"), ("completion_tokens", "output_tokens")):
        count, observed = record.get(native), usage.get(response)
        if (type(count) is not int or type(observed) is not int
                or not 0 <= count <= 1 << 30 or count != observed):
            return False
    return True


async def _refuse_legacy_schema(connection):
    # Catalog metadata is visible without granting the edge access to historical
    # ledger rows. A separate schema alone cannot prove an old run was completed.
    cursor = await connection.execute(LEGACY_SCHEMA_QUERY)
    if await cursor.fetchone() is not None:
        raise ValueError("legacy model ledger exists; v2 requires a fresh model database; "
                         "historical runs were not migrated")


class PostgresLedger:
    """One live owner per run, enforced with a PostgreSQL session advisory lock.

    A lost connection poisons this owner. Reconnect through open() to reconcile;
    never keep forwarding after losing the lock or an uncertain commit.
    """

    def __init__(self, connection, run_id):
        self.connection = connection
        self.run_id = run_id
        self.lock = asyncio.Lock()
        self.failed = False

    @staticmethod
    async def install_schema(administrator_dsn):
        """Operator setup only; the edge's DB role need not own the schema."""
        import psycopg

        async with asyncio.timeout(10):
            async with await psycopg.AsyncConnection.connect(
                administrator_dsn, autocommit=True, connect_timeout=5,
                options="-c statement_timeout=5000 -c lock_timeout=3000 -c search_path=openswarm_usage_v2,public",
            ) as connection:
                await _refuse_legacy_schema(connection)
                await connection.execute(SCHEMA)

    @classmethod
    async def open(cls, dsn: str, run_id: str, agents: dict[str, int], *,
                   policy_hash: str, max_attempts: int = 10000):
        import psycopg
        from psycopg.rows import dict_row

        if not re.fullmatch(r"[a-zA-Z0-9_-]{1,80}", run_id):
            raise ValueError("invalid model run ID")
        if type(agents) is not dict or not agents or len(agents) > 1000 or any(
            type(a) is not str or not re.fullmatch(r"[a-z0-9-]{1,40}/[a-z0-9-]{1,40}", a) for a in agents
        ):
            raise ValueError("model agents must be known box/agent IDs")
        if any(type(n) is not int or not 1 <= n <= 100000 for n in agents.values()):
            raise ValueError("invalid per-agent attempt cap")
        if type(max_attempts) is not int or not 1 <= max_attempts <= 100000:
            raise ValueError("invalid attempt cap")
        connection = await psycopg.AsyncConnection.connect(
            dsn, autocommit=True, row_factory=dict_row, connect_timeout=5,
            options="-c statement_timeout=5000 -c lock_timeout=3000 -c search_path=openswarm_usage_v2,public",
        )
        ledger = cls(connection, run_id)
        try:
            key = int.from_bytes(hashlib.sha256(f"openswarm-model:{run_id}".encode()).digest()[:8],
                                 "big", signed=True)
            row = await ledger._one("SELECT pg_try_advisory_lock(%s) AS owned", (key,))
            if not row["owned"]:
                raise AccountingUnavailable("another model service owns this run")
            await _refuse_legacy_schema(connection)
            digest = hashlib.sha256(encode({"schema": EVIDENCE_SCHEMA, "agents": agents,
                                            "policy": policy_hash,
                                            "max_attempts": max_attempts})).hexdigest()
            async with ledger._transaction():
                existing = await ledger._one(
                    "SELECT config_hash FROM openswarm_usage_v2.openswarm_model_runs WHERE run_id=%s", (run_id,))
                if existing:
                    if existing["config_hash"] != digest:
                        raise ValueError("existing model run configuration differs")
                else:
                    await connection.execute(
                        "INSERT INTO openswarm_usage_v2.openswarm_model_runs(run_id,config_hash,max_attempts) VALUES(%s,%s,%s)",
                        (run_id, digest, max_attempts),
                    )
                    for agent, limit in agents.items():
                        await connection.execute(
                            "INSERT INTO openswarm_usage_v2.openswarm_model_agents(run_id,agent,max_attempts) VALUES(%s,%s,%s)",
                            (run_id, agent, limit),
                        )
            await ledger.recover()
            return ledger
        except BaseException:
            await connection.close()
            raise

    @asynccontextmanager
    async def _transaction(self):
        try:
            # Include the shared connection's queue in the deadline. Otherwise
            # many individually slow transactions can leave a caller waiting
            # indefinitely before its own timeout even starts.
            async with asyncio.timeout(TRANSACTION_SECONDS), self.lock:
                if self.failed or self.connection.closed:
                    raise AccountingUnavailable("model accounting is unavailable")
                async with self.connection.transaction():
                    yield
        except (AdmissionExceeded, ValueError, PermissionError):
            raise
        except BaseException:
            self.failed = True
            raise

    async def _one(self, sql, values=()):
        cursor = await self.connection.execute(sql, values)
        return await cursor.fetchone()

    async def _event(self, attempt, kind, data):
        await self.connection.execute(
            "INSERT INTO openswarm_usage_v2.openswarm_model_events(run_id,attempt_id,kind,data) VALUES(%s,%s,%s,%s::jsonb)",
            (self.run_id, attempt, kind, json.dumps(data, allow_nan=False)),
        )

    async def admit(self, attempt: str, agent: str, *, key_hash: str,
                    policy_hash: str, body_hash: str):
        async with self._transaction():
            run = await self._one("SELECT * FROM openswarm_usage_v2.openswarm_model_runs WHERE run_id=%s FOR UPDATE",
                                  (self.run_id,))
            row = await self._one(
                "SELECT * FROM openswarm_usage_v2.openswarm_model_agents WHERE run_id=%s AND agent=%s FOR UPDATE",
                (self.run_id, agent),
            )
            if not row:
                raise PermissionError("unknown model agent")
            count = await self._one(
                "SELECT count(*) AS n, count(*) FILTER (WHERE agent=%s) AS agent_n "
                "FROM openswarm_usage_v2.openswarm_model_attempts WHERE run_id=%s", (agent, self.run_id))
            if (run["blocked"] or count["n"] >= run["max_attempts"]
                    or count["agent_n"] >= row["max_attempts"]):
                raise AdmissionExceeded("model run is held or reached its attempt limit")
            await self.connection.execute(
                "INSERT INTO openswarm_usage_v2.openswarm_model_attempts "
                "(attempt_id,run_id,agent,state,key_hash,policy_hash,body_hash) "
                "VALUES(%s,%s,%s,'admitted',%s,%s,%s)",
                (attempt, self.run_id, agent, key_hash, policy_hash, body_hash),
            )
            await self._event(attempt, "model.admit", {"agent": agent})

    async def _attempt(self, attempt):
        row = await self._one(
            "SELECT * FROM openswarm_usage_v2.openswarm_model_attempts WHERE run_id=%s AND attempt_id=%s FOR UPDATE",
            (self.run_id, attempt),
        )
        if not row:
            raise ValueError("unknown model attempt")
        return row

    async def forwarded(self, attempt):
        # This commits BEFORE calling the HTTP transport. A crash in between
        # retains uncertainty about a call that might not have reached the proxy.
        async with self._transaction():
            row = await self._attempt(attempt)
            if row["state"] != "admitted":
                raise ValueError("attempt has already been dispatched")
            await self.connection.execute(
                "UPDATE openswarm_usage_v2.openswarm_model_attempts SET state='forwarded' WHERE attempt_id=%s", (attempt,))
            await self._event(attempt, "model.attempt", {"possibly_forwarded": True})

    async def response(self, attempt, observation: dict):
        async with self._transaction():
            row = await self._attempt(attempt)
            if row["state"] != "forwarded":
                raise ValueError("attempt is not awaiting a response")
            await self.connection.execute(
                "UPDATE openswarm_usage_v2.openswarm_model_attempts SET state='response',observation=%s::jsonb "
                "WHERE attempt_id=%s", (json.dumps(observation, allow_nan=False), attempt),
            )
            await self._event(attempt, "model.response", observation)

    async def proxy_usage(self, attempt, key_hash):
        """Read native usage by host-minted call ID AND key hash; never read prices."""
        async with self._transaction():
            return await self._proxy_usage(attempt, key_hash)

    async def _proxy_usage(self, attempt, key_hash):
        cursor = await self.connection.execute(
            'SELECT request_id, prompt_tokens, completion_tokens, model, status '
            'FROM public."LiteLLM_SpendLogs" WHERE litellm_call_id=%s AND api_key=%s LIMIT 3',
            (attempt, key_hash),
        )
        return await cursor.fetchall()

    async def settle(self, attempt, *, kind: str, reason: str, proxy_records: list):
        if kind not in ("usage_verified", "usage_unknown", "not_forwarded"):
            raise ValueError("invalid settlement kind")
        async with self._transaction():
            return await self._settle(attempt, kind, reason, proxy_records)

    async def _settle(self, attempt, kind, reason, proxy_records):
        row = await self._attempt(attempt)
        if row["state"] == "terminal":
            if (row["kind"], row["reason"], row["proxy_records"]) != (kind, reason, proxy_records):
                raise ValueError("conflicting duplicate settlement")
            return row
        if kind == "not_forwarded" and (row["state"] != "admitted" or proxy_records):
            raise ValueError("a possibly forwarded call cannot be marked not forwarded")
        if kind == "usage_verified" and (row["state"] != "response"
                                         or not usage_matches(row["observation"], proxy_records)):
            raise ValueError("verified usage requires a complete matching native record")
        await self.connection.execute(
            "UPDATE openswarm_usage_v2.openswarm_model_attempts SET state='terminal',kind=%s,reason=%s,"
            "proxy_records=%s::jsonb WHERE attempt_id=%s",
            (kind, reason, json.dumps(proxy_records, allow_nan=False), attempt),
        )
        if kind == "usage_unknown":
            await self.connection.execute(
                "UPDATE openswarm_usage_v2.openswarm_model_runs SET blocked=true WHERE run_id=%s", (self.run_id,))
        await self._event(attempt, "model.call", {
            "agent": row["agent"], "usage_status": kind, "reason": reason,
            "proxy_records": proxy_records,
        })
        return await self._attempt(attempt)

    async def recover(self):
        """The exclusive owner closes interrupted attempts without inventing usage."""
        async with self._transaction():
            cursor = await self.connection.execute(
                "SELECT * FROM openswarm_usage_v2.openswarm_model_attempts WHERE run_id=%s AND state!='terminal' "
                "ORDER BY attempt_id FOR UPDATE", (self.run_id,),
            )
            for row in await cursor.fetchall():
                before = row["state"] == "admitted"
                records = [] if before else await self._proxy_usage(row["attempt_id"], row["key_hash"])
                await self._settle(row["attempt_id"], "not_forwarded" if before else "usage_unknown",
                                   "restart_before_dispatch" if before else "restart_unknown_usage",
                                   records)

    async def evidence(self):
        async with self._transaction():
            run = await self._one("SELECT * FROM openswarm_usage_v2.openswarm_model_runs WHERE run_id=%s", (self.run_id,))
            cursor = await self.connection.execute(
                "SELECT * FROM openswarm_usage_v2.openswarm_model_attempts WHERE run_id=%s ORDER BY attempt_id",
                (self.run_id,),
            )
            attempts = await cursor.fetchall()
            pending = sum(r["state"] != "terminal" for r in attempts)
            return {"schema": EVIDENCE_SCHEMA, "run": run, "attempts": attempts, "pending": pending,
                    "reconciled": not run["blocked"] and pending == 0}

    async def close(self):
        await self.connection.close()
