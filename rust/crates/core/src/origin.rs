use std::future::Future;

use paseo_protocol::Hello;
pub use paseo_protocol::{MessageOrigin, OriginDevice};

use crate::clients::sanitize_display;

tokio::task_local! {
    static ORIGIN: Option<MessageOrigin>;
}

pub fn current() -> Option<MessageOrigin> {
    ORIGIN.try_with(Clone::clone).ok().flatten()
}

pub async fn scope<F: Future>(origin: Option<MessageOrigin>, f: F) -> F::Output {
    ORIGIN.scope(origin, f).await
}

tokio::task_local! {
    static DISPATCH: Option<String>;
}

pub fn dispatch_id() -> Option<String> {
    DISPATCH.try_with(Clone::clone).ok().flatten()
}

pub async fn with_dispatch<F: Future>(id: Option<String>, f: F) -> F::Output {
    DISPATCH.scope(id, f).await
}

const KINDS: &[&str] = &["desktop", "web", "ios", "android", "cli"];

pub fn from_hello(hello: &Hello) -> MessageOrigin {
    let clean = |v: Option<&str>| v.map(sanitize_display).filter(|s| !s.is_empty());
    let info = hello.client_info.clone().unwrap_or_default();
    let device = info
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|k| KINDS.contains(k))
        .map(|kind| OriginDevice {
            name: clean(info.name.as_deref()),
            kind: kind.into(),
            platform: clean(info.platform.as_deref()),
            app_version: clean(hello.app_version.as_deref()),
        });
    MessageOrigin {
        kind: "device".into(),
        device,
        client_id: clean(hello.client_id.as_deref()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::ClientInfo;

    #[test]
    fn a_hello_with_a_device_kind_names_the_device() {
        let hello = Hello {
            client_id: Some("cid_1".into()),
            app_version: Some("0.20.0".into()),
            client_info: Some(ClientInfo {
                name: Some("Mo's\u{202E} iPhone".into()),
                platform: Some("ios".into()),
                kind: Some("ios".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let o = from_hello(&hello);
        assert_eq!(o.kind, "device");
        assert_eq!(o.client_id.as_deref(), Some("cid_1"));
        let d = o.device.expect("device");
        assert_eq!(d.name.as_deref(), Some("Mo's iPhone"));
        assert_eq!(d.kind, "ios");
        assert_eq!(d.app_version.as_deref(), Some("0.20.0"));
    }

    #[test]
    fn an_old_hello_is_an_unknown_device() {
        let old = Hello {
            client: Some("app".into()),
            ..Default::default()
        };
        assert_eq!(from_hello(&old).device, None);
        let odd = Hello {
            client_info: Some(ClientInfo {
                kind: Some("toaster".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(from_hello(&odd).device, None);
    }

    #[tokio::test]
    async fn scope_sets_current_and_nothing_leaks_outside() {
        assert_eq!(current(), None);
        let o = MessageOrigin::source("schedule", "sch_1");
        let seen = scope(Some(o.clone()), async { current() }).await;
        assert_eq!(seen, Some(o));
        assert_eq!(current(), None);
    }
}
