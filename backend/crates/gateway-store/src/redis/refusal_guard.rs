//! 内容级 429 拒绝护栏与有界脱敏诊断的 Redis Lua 原子实现

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use gateway_core::provider_ports::{
    ProviderRefusalGuardPort, ProviderStoreError, ProviderStoreErrorKind, RefusalGuardDecision,
    RefusalGuardRecord,
};
use gateway_core::routing::ProviderKind;
use redis::aio::ConnectionManager;

use super::namespace;
use crate::StoreResult;

const STATE_EXTRA_RETENTION_SECS: u64 = 120;
const MAX_DIAGNOSTIC_PAYLOAD_BYTES: usize = 4096;

const CHECK_OR_PROBE_SCRIPT: &str = r#"
local key = KEYS[1]
local now_ms = tonumber(ARGV[1])
local probe_lease_ms = tonumber(ARGV[2])

local raw = redis.call('GET', key)
if not raw then
  return {'allow', '0', '0', '0'}
end
local ok, state = pcall(cjson.decode, raw)
if not ok or type(state) ~= 'table' then
  return {'allow', '0', '0', '0'}
end

local gen = tonumber(state.generation or 0)
local strikes = tonumber(state.strikes or 1)
local blocked_until = tonumber(state.blockedUntilMs or 0)
local probe_until = tonumber(state.probeUntilMs or 0)

if blocked_until > now_ms then
  local rem_ms = blocked_until - now_ms
  return {'reject', tostring(rem_ms), tostring(gen), tostring(strikes)}
end

if probe_until > now_ms then
  local rem_ms = probe_until - now_ms
  return {'reject', tostring(rem_ms), tostring(gen), tostring(strikes)}
end

state.probeUntilMs = now_ms + probe_lease_ms
local ttl = redis.call('TTL', key)
if ttl < 1 then
  ttl = math.max(math.ceil(probe_lease_ms / 1000) + 30, 60)
end
redis.call('SET', key, cjson.encode(state), 'EX', ttl)
return {'probe', '0', tostring(gen), tostring(strikes)}
"#;

const RECORD_BARE_429_SCRIPT: &str = r#"
local key = KEYS[1]
local global_idx = KEYS[2]
local tenant_idx = KEYS[3]
local now_ms = tonumber(ARGV[1])
local extra_retention_sec = tonumber(ARGV[2])
local max_total = tonumber(ARGV[3])
local max_tenant = tonumber(ARGV[4])
local member = ARGV[5]
local ladder_count = tonumber(ARGV[6])

local gen = 1
local strikes = 1
local raw = redis.call('GET', key)
if raw then
  local ok, state = pcall(cjson.decode, raw)
  if ok and type(state) == 'table' then
    gen = tonumber(state.generation or 0) + 1
    strikes = tonumber(state.strikes or 0) + 1
  end
end

local ladder_idx = strikes
if ladder_idx > ladder_count then
  ladder_idx = ladder_count
end
if ladder_idx < 1 then
  ladder_idx = 1
end
local cooldown_sec = tonumber(ARGV[6 + ladder_idx]) or 30
local blocked_until = now_ms + (cooldown_sec * 1000)
local ttl_sec = cooldown_sec + extra_retention_sec
local state = {
  generation = gen,
  strikes = strikes,
  blockedUntilMs = blocked_until,
  probeUntilMs = 0
}
redis.call('SET', key, cjson.encode(state), 'EX', ttl_sec)

redis.call('ZADD', global_idx, blocked_until, member)
redis.call('ZREMRANGEBYSCORE', global_idx, '-inf', now_ms - (extra_retention_sec * 1000))
local gcard = redis.call('ZCARD', global_idx)
if gcard > max_total then
  redis.call('ZREMRANGEBYRANK', global_idx, 0, gcard - max_total - 1)
end
redis.call('EXPIRE', global_idx, ttl_sec + 300)

redis.call('ZADD', tenant_idx, blocked_until, member)
redis.call('ZREMRANGEBYSCORE', tenant_idx, '-inf', now_ms - (extra_retention_sec * 1000))
local tcard = redis.call('ZCARD', tenant_idx)
if tcard > max_tenant then
  redis.call('ZREMRANGEBYRANK', tenant_idx, 0, tcard - max_tenant - 1)
end
redis.call('EXPIRE', tenant_idx, ttl_sec + 300)

return {tostring(gen), tostring(strikes), tostring(cooldown_sec)}
"#;

const CLEAR_IF_GEN_SCRIPT: &str = r#"
local key = KEYS[1]
local global_idx = KEYS[2]
local tenant_idx = KEYS[3]
local expected_gen = tonumber(ARGV[1])
local member = ARGV[2]

local raw = redis.call('GET', key)
if not raw then
  return 0
end
local ok, state = pcall(cjson.decode, raw)
if not ok or type(state) ~= 'table' then
  return 0
end
if tonumber(state.generation or -1) ~= expected_gen then
  return 0
end
redis.call('DEL', key)
redis.call('ZREM', global_idx, member)
redis.call('ZREM', tenant_idx, member)
return 1
"#;

const APPEND_DIAG_SCRIPT: &str = r#"
local key = KEYS[1]
local payload = ARGV[1]
local max_len = tonumber(ARGV[2])
local ttl_sec = tonumber(ARGV[3])
redis.call('LPUSH', key, payload)
redis.call('LTRIM', key, 0, max_len - 1)
redis.call('EXPIRE', key, ttl_sec)
return 1
"#;

#[derive(Clone)]
pub struct RedisProviderRefusalGuardRepository {
    connection: ConnectionManager,
    namespace: String,
}

impl RedisProviderRefusalGuardRepository {
    pub fn new(connection: ConnectionManager, key_namespace: &str) -> StoreResult<Self> {
        Ok(Self {
            connection,
            namespace: namespace(key_namespace)?,
        })
    }

    fn state_key(&self, provider: &ProviderKind, content_hmac: &str) -> String {
        format!(
            "{}:refusal-guard:{}:entry:{{{}}}",
            self.namespace,
            provider.as_str(),
            content_hmac
        )
    }

    fn global_index_key(&self, provider: &ProviderKind) -> String {
        format!(
            "{}:refusal-guard:{}:idx:global",
            self.namespace,
            provider.as_str()
        )
    }

    fn tenant_index_key(&self, provider: &ProviderKind, tenant_hash: &str) -> String {
        format!(
            "{}:refusal-guard:{}:idx:t:{}",
            self.namespace,
            provider.as_str(),
            tenant_hash
        )
    }

    fn diagnostic_key(&self, provider: &ProviderKind) -> String {
        format!(
            "{}:refusal-guard:{}:diag:ring",
            self.namespace,
            provider.as_str()
        )
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl ProviderRefusalGuardPort for RedisProviderRefusalGuardRepository {
    fn check_or_acquire_probe<'a>(
        &'a self,
        provider_kind: &'a ProviderKind,
        _tenant_hash: &'a str,
        content_hmac: &'a str,
        probe_lease: Duration,
    ) -> BoxFuture<'a, Result<RefusalGuardDecision, ProviderStoreError>> {
        Box::pin(async move {
            let mut connection = self.connection.clone();
            let lease_ms = u64::try_from(probe_lease.as_millis())
                .unwrap_or(30_000)
                .max(1_000);
            let reply = redis::Script::new(CHECK_OR_PROBE_SCRIPT)
                .key(self.state_key(provider_kind, content_hmac))
                .arg(now_millis())
                .arg(lease_ms)
                .invoke_async::<Vec<String>>(&mut connection)
                .await
                .map_err(|source| crate::provider_unavailable("check refusal guard", source))?;
            if reply.len() < 4 {
                return Ok(RefusalGuardDecision::Allow);
            }
            let generation = reply[2].parse::<u64>().unwrap_or(0);
            let strikes = reply[3].parse::<u32>().unwrap_or(1);
            match reply[0].as_str() {
                "reject" => {
                    let rem_ms = reply[1].parse::<u64>().unwrap_or(1_000).max(1_000);
                    Ok(RefusalGuardDecision::Reject {
                        retry_after: Duration::from_millis(rem_ms),
                        generation,
                        strikes,
                    })
                }
                "probe" => Ok(RefusalGuardDecision::Probe { generation }),
                _ => Ok(RefusalGuardDecision::Allow),
            }
        })
    }

    fn record_bare_429<'a>(
        &'a self,
        provider_kind: &'a ProviderKind,
        tenant_hash: &'a str,
        content_hmac: &'a str,
        ladder_secs: &'a [u64],
        max_total_entries: usize,
        max_tenant_entries: usize,
    ) -> BoxFuture<'a, Result<RefusalGuardRecord, ProviderStoreError>> {
        Box::pin(async move {
            let ladder = if ladder_secs.is_empty() {
                &[30u64, 120u64, 300u64][..]
            } else {
                ladder_secs
            };
            let mut connection = self.connection.clone();
            let script = redis::Script::new(RECORD_BARE_429_SCRIPT);
            let mut invocation = script.key(self.state_key(provider_kind, content_hmac));
            invocation
                .key(self.global_index_key(provider_kind))
                .key(self.tenant_index_key(provider_kind, tenant_hash))
                .arg(now_millis())
                .arg(STATE_EXTRA_RETENTION_SECS)
                .arg(max_total_entries.max(1))
                .arg(max_tenant_entries.max(1))
                .arg(content_hmac)
                .arg(ladder.len());
            for secs in ladder {
                invocation.arg((*secs).max(1));
            }
            let reply = invocation
                .invoke_async::<Vec<String>>(&mut connection)
                .await
                .map_err(|source| {
                    crate::provider_unavailable("record refusal guard bare 429", source)
                })?;
            if reply.len() < 3 {
                return Err(ProviderStoreError::new(
                    ProviderStoreErrorKind::InvalidData,
                    "decode refusal guard record reply",
                ));
            }
            Ok(RefusalGuardRecord {
                generation: reply[0].parse::<u64>().unwrap_or(1),
                strikes: reply[1].parse::<u32>().unwrap_or(1),
                cooldown: Duration::from_secs(reply[2].parse::<u64>().unwrap_or(30)),
            })
        })
    }

    fn clear_if_generation<'a>(
        &'a self,
        provider_kind: &'a ProviderKind,
        tenant_hash: &'a str,
        content_hmac: &'a str,
        expected_generation: u64,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>> {
        Box::pin(async move {
            let mut connection = self.connection.clone();
            let cleared = redis::Script::new(CLEAR_IF_GEN_SCRIPT)
                .key(self.state_key(provider_kind, content_hmac))
                .key(self.global_index_key(provider_kind))
                .key(self.tenant_index_key(provider_kind, tenant_hash))
                .arg(expected_generation)
                .arg(content_hmac)
                .invoke_async::<u64>(&mut connection)
                .await
                .map_err(|source| crate::provider_unavailable("clear refusal guard", source))?;
            Ok(cleared > 0)
        })
    }

    fn append_redacted_diagnostic<'a>(
        &'a self,
        provider_kind: &'a ProviderKind,
        payload_json: &'a str,
        max_entries: usize,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<(), ProviderStoreError>> {
        Box::pin(async move {
            if payload_json.len() > MAX_DIAGNOSTIC_PAYLOAD_BYTES {
                return Ok(());
            }
            let mut connection = self.connection.clone();
            let _ = redis::Script::new(APPEND_DIAG_SCRIPT)
                .key(self.diagnostic_key(provider_kind))
                .arg(payload_json)
                .arg(max_entries.clamp(1, 2048))
                .arg(ttl.as_secs().clamp(60, 86_400))
                .invoke_async::<u64>(&mut connection)
                .await
                .map_err(|source| {
                    crate::provider_unavailable("append redacted refusal diagnostic", source)
                })?;
            Ok(())
        })
    }
}
