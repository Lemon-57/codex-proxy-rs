//! 进程内唯一的 Team 状态：加载、按文档差量落盘、对外快照

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{Arc, RwLock},
};

use gateway_fleet_kit::{Fault, FleetHost, ProtocolRunner, RsPusher, RsReauthorizer, fault};
use serde_json::{Value, json};

use crate::json::{arr, now_iso, s, set};

pub(crate) const SETTINGS: &str = "team.settings";
pub(crate) const MOTHERS: &str = "team.mothers";
pub(crate) const CHILDREN: &str = "team.children";
pub(crate) const HISTORY: &str = "team.history";
pub(crate) const META: &str = "team.meta";
const MAIN: &str = "main";

/// 所有业务函数共用的只读上下文
pub(crate) struct Ctx {
    pub host: Arc<dyn FleetHost>,
    pub runner: Arc<dyn ProtocolRunner>,
    pub pusher: Arc<dyn RsPusher>,
    pub reauth: Arc<dyn RsReauthorizer>,
    published: RwLock<Arc<Value>>,
    pub(crate) directory: tokio::sync::Mutex<Option<crate::gateway::TeamDirectory>>,
}

impl Ctx {
    pub(crate) fn new(
        host: Arc<dyn FleetHost>,
        runner: Arc<dyn ProtocolRunner>,
        pusher: Arc<dyn RsPusher>,
        reauth: Arc<dyn RsReauthorizer>,
    ) -> Self {
        Self {
            host,
            runner,
            pusher,
            reauth,
            published: RwLock::new(Arc::new(Value::Null)),
            directory: tokio::sync::Mutex::new(None),
        }
    }

    /// 落盘并刷新对外快照；等同原实现里的 `await persist()`。落盘失败只记入快照的 `storageError`
    pub(crate) async fn checkpoint(&self, st: &mut State) {
        let failure = st.persist(self.host.as_ref()).await.err();
        st.storage_error = failure.map(|error| error.message);
        self.publish(st);
    }

    /// 只刷新对外快照，不落盘
    pub(crate) fn publish(&self, st: &State) {
        let mut view = crate::model::public_state(st);
        if let Some(message) = &st.storage_error {
            set(&mut view, "storageError", json!(message));
        }
        let view = Arc::new(view);
        match self.published.write() {
            Ok(mut slot) => *slot = view,
            Err(poisoned) => *poisoned.into_inner() = view,
        }
    }

    /// 最近一次发布的对外快照；尚未加载时为 Null
    pub(crate) fn snapshot(&self) -> Arc<Value> {
        match self.published.read() {
            Ok(slot) => Arc::clone(&slot),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    /// 清空对外快照，使下一次读取触发重新加载
    pub(crate) fn clear_snapshot(&self) {
        let empty = Arc::new(Value::Null);
        match self.published.write() {
            Ok(mut slot) => *slot = empty,
            Err(poisoned) => *poisoned.into_inner() = empty,
        }
    }
}

/// 内存中的全部 Team 数据；字段名与 team-rotation 的 `state` 相同
pub(crate) struct State {
    pub settings: Value,
    pub mothers: Vec<Value>,
    pub children: Vec<Value>,
    /// 最新的在前，最多 200 条
    pub history: Vec<Value>,
    /// 根级杂项：`rsTokenHandoffs`、`updatedAt`
    pub meta: Value,
    pub(crate) storage_error: Option<String>,
    stored: HashMap<(&'static str, String), u64>,
}

fn fingerprint(value: &Value) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.to_string().hash(&mut hasher);
    hasher.finish()
}

impl State {
    /// 测试用：直接给定设置、母号与子号，不经过存储加载
    #[cfg(test)]
    pub(crate) fn for_test(settings: Value, mothers: Vec<Value>, children: Vec<Value>) -> Self {
        Self {
            settings,
            mothers,
            children,
            history: Vec::new(),
            meta: json!({}),
            storage_error: None,
            stored: HashMap::new(),
        }
    }

    pub(crate) async fn load(host: &dyn FleetHost) -> Result<Self, Fault> {
        let mut stored = HashMap::new();
        let single = |collection: &'static str,
                      docs: Vec<gateway_fleet_kit::Doc>,
                      stored: &mut HashMap<(&'static str, String), u64>| {
            let mut found = Value::Null;
            for doc in docs {
                stored.insert((collection, doc.key.clone()), fingerprint(&doc.value));
                if doc.key == MAIN {
                    found = doc.value;
                }
            }
            found
        };
        let settings = single(SETTINGS, host.doc_list(SETTINGS).await?, &mut stored);
        let meta = single(META, host.doc_list(META).await?, &mut stored);
        let history = single(HISTORY, host.doc_list(HISTORY).await?, &mut stored);
        let mut many = |collection: &'static str, docs: Vec<gateway_fleet_kit::Doc>| {
            docs.into_iter()
                .map(|doc| {
                    stored.insert((collection, doc.key), fingerprint(&doc.value));
                    doc.value
                })
                .collect::<Vec<_>>()
        };
        let mothers = many(MOTHERS, host.doc_list(MOTHERS).await?);
        let children = many(CHILDREN, host.doc_list(CHILDREN).await?);
        let mut state = Self {
            settings,
            mothers,
            children,
            history: arr(&history, "items").to_vec(),
            meta,
            storage_error: None,
            stored,
        };
        crate::model::normalize_loaded_state(&mut state);
        crate::auth::repair_stale_team_join_login_state(&mut state);
        Ok(state)
    }

    /// 只写入内容有变化的文档，并删除内存里已不存在的母号与子号
    pub(crate) async fn persist(&mut self, host: &dyn FleetHost) -> Result<(), Fault> {
        set(&mut self.meta, "updatedAt", json!(now_iso()));
        let mut desired: Vec<(&'static str, String, Value)> = vec![
            (SETTINGS, MAIN.to_owned(), self.settings.clone()),
            (META, MAIN.to_owned(), self.meta.clone()),
            (HISTORY, MAIN.to_owned(), json!({ "items": self.history })),
        ];
        for (collection, items) in [(MOTHERS, &self.mothers), (CHILDREN, &self.children)] {
            for item in items {
                let id = s(item, "id");
                if id.is_empty() || id.len() > 200 || id.chars().any(char::is_control) {
                    return Err(fault("存在缺少有效 id 的记录，未写入存储"));
                }
                desired.push((collection, id.to_owned(), item.clone()));
            }
        }
        let mut kept = HashMap::with_capacity(desired.len());
        for (collection, key, value) in desired {
            let mark = fingerprint(&value);
            if self.stored.get(&(collection, key.clone())) != Some(&mark) {
                host.doc_set(collection, &key, value).await?;
                self.stored.insert((collection, key.clone()), mark);
            }
            kept.insert((collection, key), mark);
        }
        let removed = self
            .stored
            .keys()
            .filter(|entry| !kept.contains_key(*entry))
            .cloned()
            .collect::<Vec<_>>();
        // 防御性上限：业务上不存在一次删掉过半记录的操作，出现时宁可不删
        if removed.len() > 100 && removed.len() > self.stored.len() / 2 {
            return Err(fault("拒绝一次删除过多记录，存储未做删除"));
        }
        for (collection, key) in removed {
            host.doc_delete(collection, &key).await?;
            self.stored.remove(&(collection, key));
        }
        Ok(())
    }

    pub(crate) fn mother(&self, id: &str) -> Option<&Value> {
        self.mothers.iter().find(|item| s(item, "id") == id)
    }

    pub(crate) fn child(&self, id: &str) -> Option<&Value> {
        self.children.iter().find(|item| s(item, "id") == id)
    }

    /// 就地修改一个母号；不存在返回 false。闭包内不能 `.await`
    pub(crate) fn update_mother(&mut self, id: &str, change: impl FnOnce(&mut Value)) -> bool {
        match self.mothers.iter_mut().find(|item| s(item, "id") == id) {
            Some(item) => {
                change(item);
                true
            }
            None => false,
        }
    }

    /// 就地修改一个子号；不存在返回 false。闭包内不能 `.await`
    pub(crate) fn update_child(&mut self, id: &str, change: impl FnOnce(&mut Value)) -> bool {
        match self.children.iter_mut().find(|item| s(item, "id") == id) {
            Some(item) => {
                change(item);
                true
            }
            None => false,
        }
    }

    /// 等同原 `addHistory(action, detail, result, meta)`；`meta` 的字段平铺进记录
    pub(crate) fn add_history(&mut self, action: &str, detail: &str, result: &str, meta: &Value) {
        let mut entry = json!({
            "id": crate::json::new_id(),
            "time": now_iso(),
            "action": action,
            "detail": detail,
            "result": result,
        });
        if let Some(extra) = meta.as_object() {
            for (key, value) in extra {
                set(&mut entry, key, value.clone());
            }
        }
        self.history.insert(0, entry);
        self.history.truncate(200);
    }
}
