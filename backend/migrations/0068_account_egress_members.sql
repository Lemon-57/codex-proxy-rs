set local lock_timeout = '3s';

create table if not exists provider_account_egress_members (
    account_id text not null,
    position smallint not null check (position between 1 and 31),
    host text not null check (host = '127.0.0.1'),
    port integer not null check (port between 30000 and 32767),
    proxy_url text not null check (char_length(proxy_url) between 16 and 512),
    created_at timestamptz not null default now(),
    primary key (account_id, position),
    unique (host, port)
);

create table if not exists provider_account_egress_commits (
    idempotency_key text primary key check (char_length(idempotency_key) between 8 and 160),
    account_id text not null,
    request_sha256 text not null check (char_length(request_sha256) = 64),
    result_json jsonb not null,
    created_at timestamptz not null default now()
);

create table if not exists provider_account_egress_settings (
    id smallint primary key check (id = 1),
    group_writes_enabled boolean not null default false,
    routing_enabled boolean not null default true,
    activated_at timestamptz,
    revision bigint not null default 1 check (revision > 0),
    updated_at timestamptz not null default now(),
    check (not group_writes_enabled or activated_at is not null)
);

insert into provider_account_egress_settings(id) values (1) on conflict do nothing;
