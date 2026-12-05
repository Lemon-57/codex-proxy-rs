//! 冻结账号代理原值的读取点，新增拨号统一经主出口守卫或已分配出口

use std::{collections::BTreeMap, fs, path::Path};

#[test]
fn proxy_reads_are_limited_to_registered_sites() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    let getter = regex::Regex::new(r"\.\s*outbound_proxy\s*\(\s*\)").unwrap();
    let mut observed = BTreeMap::new();
    let mut directories = vec![
        crates.join("providers/openai/src"),
        crates.join("gateway-host/src"),
        crates.join("gateway-plugin/runtime/src"),
    ];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                directories.push(path);
            } else if kind.is_file() && path.extension().is_some_and(|extension| extension == "rs")
            {
                let source = fs::read_to_string(&path).unwrap();
                let count = getter.find_iter(&source).count();
                if count > 0 {
                    let relative = path
                        .strip_prefix(crates)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    observed.insert(relative, count);
                }
            }
        }
    }

    let allowed = [
        ("providers/openai/src/admin/credentials.rs", 1), // 新账号的显式代理投影
        ("providers/openai/src/credential/admin.rs", 2),  // 导出与存在性检查
        ("providers/openai/src/credential/oauth.rs", 2), // 新账号 pending mutation 的换票与持久化输入
        ("providers/openai/src/credential/refresh.rs", 4), // 刷新前与确认 401 前比较账号快照
        ("providers/openai/src/credential/selector.rs", 2), // 无组账号的请求排除比较
        ("providers/openai/src/transport/client/backend.rs", 1), // 主出口守卫唯一的账号代理取值
        ("gateway-host/src/peer.rs", 1),                 // 互联刷新先校验主出口阻断
        ("gateway-plugin/runtime/src/callback/invocation.rs", 1), // 上游适配器的受管 HTTP 代理
        ("gateway-plugin/runtime/src/callback/upstream/mod.rs", 1), // 上游适配器的受管 WS 代理
    ]
    .into_iter()
    .map(|(path, count)| (path.to_owned(), count))
    .collect::<BTreeMap<_, _>>();
    assert_eq!(
        observed, allowed,
        "register non-dial reads and use dial_proxy or an assignment for dialing"
    );
}
