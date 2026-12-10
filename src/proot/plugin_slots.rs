//! MFP v1 可替换插槽（供终端把 proot 当作 session-backend 插件时共用）。
//!
//! 官方 session-backend:x11 只是默认 bundle；第三方插件可覆盖它，禁用后恢复。
//! 唯一不可替换的是官方市场信任锚 `market.official`。

/// 官方内置能力注册进插槽表时使用的 owner。
pub const OFFICIAL_BUNDLE_OWNER: &str = "bundle.official";
/// 官方市场信任锚 id。
pub const OFFICIAL_MARKET_ID: &str = "market.official";
/// 官方市场本体插槽，唯一不允许第三方覆盖的 key。
pub const OFFICIAL_MARKET_SLOT: &str = "provider:market.official";

/// 判断给定插槽是否属于不可替换的信任锚。
/// `kernel.*` 不是保留命名空间：官方默认功能与第三方走同一张表。
pub fn is_reserved_slot(slot: &str) -> bool {
    slot.split([':', '/'])
        .any(|part| part == OFFICIAL_MARKET_ID)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotEntry {
    pub slot: String,
    pub owner: String,
    pub value: String,
}

struct OverrideRecord {
    owner: String,
    slot: String,
    previous: Option<SlotEntry>,
}

/// 零依赖可逆插槽表：default → provide → revoke。
#[derive(Default)]
pub struct SlotRegistry {
    active: Vec<SlotEntry>,
    history: Vec<OverrideRecord>,
}

impl SlotRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记官方默认实现；重复登记按覆盖处理。
    pub fn register_default(&mut self, slot: &str, value: &str) {
        self.put(SlotEntry {
            slot: slot.to_string(),
            owner: OFFICIAL_BUNDLE_OWNER.to_string(),
            value: value.to_string(),
        });
    }

    /// 覆盖插槽并返回被替换者；信任锚插槽直接拒绝。
    pub fn provide(
        &mut self,
        slot: &str,
        owner: &str,
        value: &str,
    ) -> Result<Option<SlotEntry>, String> {
        if is_reserved_slot(slot) {
            return Err(format!("reserved slot cannot be replaced: {slot}"));
        }
        if owner == OFFICIAL_MARKET_ID {
            return Err(format!(
                "trust anchor cannot provide third-party slot: {owner}"
            ));
        }
        let previous = self.active.iter().find(|e| e.slot == slot).cloned();
        self.put(SlotEntry {
            slot: slot.to_string(),
            owner: owner.to_string(),
            value: value.to_string(),
        });
        self.history.push(OverrideRecord {
            owner: owner.to_string(),
            slot: slot.to_string(),
            previous: previous.clone(),
        });
        Ok(previous)
    }

    /// 撤销 owner 的全部覆盖，严格后入先出恢复。
    pub fn revoke(&mut self, owner: &str) -> Vec<String> {
        let mut restored = Vec::new();
        let mut i = self.history.len();
        while i > 0 {
            i -= 1;
            if self.history[i].owner != owner {
                continue;
            }
            let record = self.history.remove(i);
            self.active.retain(|e| e.slot != record.slot);
            if let Some(previous) = record.previous {
                self.active.push(previous);
            }
            restored.push(record.slot);
        }
        restored
    }

    pub fn resolve(&self, slot: &str) -> Option<&str> {
        self.active
            .iter()
            .find(|e| e.slot == slot)
            .map(|e| e.value.as_str())
    }

    pub fn owner_of(&self, slot: &str) -> Option<&str> {
        self.active
            .iter()
            .find(|e| e.slot == slot)
            .map(|e| e.owner.as_str())
    }

    fn put(&mut self, entry: SlotEntry) {
        self.active.retain(|e| e.slot != entry.slot);
        self.active.push(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_slot_is_only_market_official() {
        assert!(is_reserved_slot(OFFICIAL_MARKET_SLOT));
        assert!(is_reserved_slot("provider:market.official/x11"));
        assert!(!is_reserved_slot("session-backend:x11"));
        assert!(!is_reserved_slot("kernel.renderer"));
    }

    #[test]
    fn official_slot_is_replaceable_and_restorable() {
        let mut registry = SlotRegistry::new();
        registry.register_default("session-backend:x11", "official-x11");
        assert_eq!(
            registry.resolve("session-backend:x11"),
            Some("official-x11")
        );
        assert_eq!(
            registry.owner_of("session-backend:x11"),
            Some(OFFICIAL_BUNDLE_OWNER)
        );

        let prev = registry
            .provide("session-backend:x11", "plugin.vnc", "third-vnc")
            .unwrap();
        assert_eq!(prev.unwrap().owner, OFFICIAL_BUNDLE_OWNER);
        assert_eq!(registry.resolve("session-backend:x11"), Some("third-vnc"));

        assert_eq!(
            registry.revoke("plugin.vnc"),
            vec!["session-backend:x11".to_string()]
        );
        assert_eq!(
            registry.resolve("session-backend:x11"),
            Some("official-x11")
        );
    }

    #[test]
    fn multiple_overrides_are_revoked_in_reverse_order() {
        let mut registry = SlotRegistry::new();
        registry.register_default("kernel.renderer", "official");
        registry.provide("kernel.renderer", "a", "a").unwrap();
        registry.provide("kernel.renderer", "b", "b").unwrap();
        assert_eq!(registry.resolve("kernel.renderer"), Some("b"));
        assert_eq!(registry.revoke("b"), vec!["kernel.renderer".to_string()]);
        assert_eq!(registry.resolve("kernel.renderer"), Some("a"));
        assert_eq!(registry.revoke("a"), vec!["kernel.renderer".to_string()]);
        assert_eq!(registry.resolve("kernel.renderer"), Some("official"));
    }

    #[test]
    fn market_anchor_cannot_be_overridden() {
        let mut registry = SlotRegistry::new();
        registry.register_default(OFFICIAL_MARKET_SLOT, "official-market");
        assert!(registry
            .provide(OFFICIAL_MARKET_SLOT, "plugin.evil", "fake")
            .is_err());
        assert_eq!(
            registry.resolve(OFFICIAL_MARKET_SLOT),
            Some("official-market")
        );
    }
}
