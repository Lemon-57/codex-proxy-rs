set local lock_timeout = '5ms';
set local statement_timeout = '500ms';

-- 空数组表示已加入排班但没有班次，移出排班删除整行
create table account_schedules (
  id bigint generated always as identity primary key,
  account_id text unique references provider_accounts(id) on delete cascade,
  group_id text unique references account_groups(id) on delete cascade,
  shifts jsonb not null check (jsonb_typeof(shifts) = 'array'),
  check (num_nonnulls(account_id, group_id) = 1)
);

alter table runtime_settings
  add column account_schedule_policy jsonb not null
    default '{"enabled":true,"offShiftSession":"keep","earlyFinish":false,"limitPercent":80}'::jsonb,
  add column antigravity_background_refresh boolean not null default true;

-- 截止时间只在额度耗尽或点数放行时有效，由代码与访问状态一同写入
-- 合并前版本在蓝绿重叠期仍会改写额度状态而不认识此列，CHECK 待旧版本退役后另行追加
alter table provider_accounts add column quota_exhaustion_deadline timestamptz;

-- 已有 Antigravity 快照也应在首个模型可重试时释放整号，点数策略切换沿用同一截止时间
update provider_accounts
set quota_exhaustion_deadline = least(
  quota_reset_at,
  case when quota_reset_at is null or jsonb_path_exists(
    provider_quota_json, '$.models.* ? (!exists(@.resetTime) || @.resetTime == null)'
  ) then quota_access_observed_at + interval '5 minutes' end
)
where provider_kind = 'antigravity' and authentication_kind = 'oauth'
  and (quota_access_state = 'exhausted' or quota_evidence = 'credits_available');
