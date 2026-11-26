-- 按平台与套餐覆盖默认账号并发（加法式迁移，兼容旧实例平滑过渡）
do $$
begin
    if not exists (
        select 1
        from information_schema.columns
        where table_schema = current_schema()
          and table_name = 'runtime_settings'
          and column_name = 'default_concurrency_rules_json'
    ) then
        alter table runtime_settings
            add column default_concurrency_rules_json jsonb not null default '{}'::jsonb;
    end if;
    if not exists (
        select 1
        from pg_constraint
        where conname = 'runtime_settings_default_concurrency_rules_object'
          and conrelid = 'runtime_settings'::regclass
    ) then
        alter table runtime_settings
            add constraint runtime_settings_default_concurrency_rules_object
            check (jsonb_typeof(default_concurrency_rules_json) = 'object');
    end if;
end $$;
