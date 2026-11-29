-- 投影以源快照重算，保留 source_version/version 缺省值以兼容热回退中的 v3.59.0 实例
alter table request_analytics_facts
    alter column source_version set default 0,
    alter column source_version drop not null;

-- 制品读取统一使用元数据版本，平台表继续约束同版本同平台的包身份
alter table plugin_artifacts
    add constraint plugin_artifacts_metadata_version_ck check (
        metadata_json ? 'version'
        and jsonb_typeof(metadata_json->'version') = 'string'
        and length(metadata_json->>'version') between 1 and 128
    ),
    alter column version set default '',
    alter column version drop not null;

-- 费用事件按请求去重、按 Key 和完成时间重算，复合索引覆盖现行读取
drop index if exists client_api_key_charge_events_client_api_key_id;

-- 删除制品时按摘要级联清理所有实例的历史配置
create index if not exists plugin_version_configurations_artifact_sha256_idx
    on plugin_version_configurations (artifact_sha256);
