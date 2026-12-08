set local lock_timeout = '5ms';
set local statement_timeout = '500ms';

-- 补号器在启用付费账号前写入供应商截止时间，RS 在该时刻后不再为新请求取租约
alter table provider_accounts add column scheduling_ends_at timestamptz;
