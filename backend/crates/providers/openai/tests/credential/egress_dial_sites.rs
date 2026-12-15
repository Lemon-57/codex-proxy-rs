//! 冻结账号代理原值的读取点，新增拨号统一经主出口守卫或已分配出口

use std::{collections::BTreeMap, fs, path::Path};

#[test]
fn proxy_reads_are_limited_to_registered_sites() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    let getter = regex::Regex::new(r"(?:\.|::)\s*(?:effective_)?outbound_proxy\b").unwrap();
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
                // 同一行可能比较两个代理值，按物理位置保留不同位置的相同文本
                let matching_lines = getter
                    .find_iter(&source)
                    .map(|site| {
                        let start = source[..site.start()].rfind('\n').map_or(0, |pos| pos + 1);
                        let end = source[site.end()..]
                            .find('\n')
                            .map_or(source.len(), |pos| site.end() + pos);
                        (start, source[start..end].trim().to_owned())
                    })
                    .collect::<BTreeMap<_, _>>();
                if !matching_lines.is_empty() {
                    let relative = path
                        .strip_prefix(crates)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    let mut lines = matching_lines.into_values().collect::<Vec<_>>();
                    lines.sort_unstable();
                    observed.insert(relative, lines);
                }
            }
        }
    }

    let allowed: &[(&str, &[&str])] = &[
        (
            "providers/openai/src/admin/credentials.rs",
            &[
                "outbound_proxy: account.outbound_proxy().cloned(),", // 新账号的显式代理投影
                ".with_outbound_proxy(account.outbound_proxy.clone())", // 导入数据转为账号记录
            ],
        ),
        (
            "providers/openai/src/credential/admin/document.rs",
            &[
                r#"account.outbound_proxy = if ["outboundProxyUrl", "outbound_proxy_url", "proxy_key"]"#, // 导入字段解析
            ],
        ),
        (
            "providers/openai/src/credential/admin/import.rs",
            &[
                ".with_outbound_proxy(candidate.outbound_proxy);", // 新账号导入
                "candidate.outbound_proxy.as_ref(),",              // 新账号换票与 PAT 校验
                ".outbound_proxy", // 拨号前检查导入代理是否落在附加出口保留段
            ],
        ),
        (
            "providers/openai/src/credential/admin/refresh.rs",
            &["if current.account.outbound_proxy().is_none()"], // 替换 RT 前检查主出口存在
        ),
        (
            "providers/openai/src/credential/egress.rs",
            &["} else if !diagnostic && attempt.excludes_proxy(account.outbound_proxy()) {"], // 无组账号的排除比较
        ),
        (
            "providers/openai/src/credential/oauth.rs",
            &[
                ".map_or(pending.mutation.outbound_proxy(), |current| {", // 新账号换票
                ".with_outbound_proxy(mutation.outbound_proxy().cloned()),", // 新账号持久化
            ],
        ),
        (
            "providers/openai/src/credential/refresh.rs",
            &[
                "&& current.outbound_proxy() == account.outbound_proxy()", // 首次刷新前比较
                "&& current.outbound_proxy() == account.outbound_proxy()", // 确认 401 前再比较
            ],
        ),
        (
            "providers/openai/src/credential/selector/feedback.rs",
            &[
                "|| latest.outbound_proxy() != sent.outbound_proxy()", // 401 重试前核对出口
                "|| current.outbound_proxy() != account.outbound_proxy()", // 成功反馈前核对出口
            ],
        ),
        (
            "providers/openai/src/credential/selector/scheduling.rs",
            &["&& !request.attempt.excludes_proxy(account.outbound_proxy());"], // WebSocket 拒绝诊断的排除比较
        ),
        (
            "providers/openai/src/transport/client/backend.rs",
            &[
                "account.outbound_proxy()",                // 主出口守卫投影
                "self.outbound_proxy.as_ref(),",           // 已绑定出口的短超时 client
                "client.outbound_proxy = proxy.cloned();", // 绑定已校验的出口
            ],
        ),
        (
            "providers/openai/src/transport/client/stream.rs",
            &[
                "opening.connection.outbound_proxy = client.outbound_proxy.clone();", // 绑定握手出口
                ".with_outbound_proxy(client.outbound_proxy.as_ref())", // 握手出口的池键
            ],
        ),
        (
            "providers/openai/src/transport/websocket/coordinator.rs",
            &[
                "request.connection.outbound_proxy.as_ref(),", // 复用已绑定出口
                "pool.acquire_proxy_capacity(request.connection.outbound_proxy.as_ref(), None)", // 该出口容量
            ],
        ),
        (
            "providers/openai/src/transport/websocket/handshake.rs",
            &["gateway_egress::for_destination(connection.outbound_proxy.as_ref(), &endpoint)"], // 已绑定出口拨号
        ),
        (
            "providers/openai/src/transport/websocket/model.rs",
            &[".outbound_proxy", ".outbound_proxy"], // 比较两个握手的已绑定出口
        ),
        (
            "gateway-host/src/peer.rs",
            &["let builder = gateway_egress::http_client(account.outbound_proxy())"], // 互联先校验主出口阻断
        ),
        (
            "gateway-plugin/runtime/src/callback/accounts.rs",
            &["let proxy = account.effective_outbound_proxy();"], // 返回代理前校验主出口阻断
        ),
        (
            "gateway-plugin/runtime/src/callback/invocation.rs",
            &[
                "let mut scope = CallbackScope::new(context, managed.account.outbound_proxy().cloned())",
            ], // 受管 HTTP 使用适配器投影
        ),
        (
            "gateway-plugin/runtime/src/callback/upstream/mod.rs",
            &["managed.account.outbound_proxy(),"], // 受管 WS 使用适配器投影
        ),
    ];
    let allowed = allowed
        .iter()
        .copied()
        .map(|(path, lines)| {
            let mut lines = lines.iter().map(ToString::to_string).collect::<Vec<_>>();
            lines.sort_unstable();
            (path.to_owned(), lines)
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        observed, allowed,
        "register non-dial reads and use dial_proxy or an assignment for dialing"
    );
}
