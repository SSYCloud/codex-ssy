//! Tests partial Cloud reconciliation without changing source-specific enablement.

use super::*;

fn skill(kind: SkillSourceKind, name: &str) -> SkillCatalogEntry {
    SkillCatalogEntry::new(
        SkillPackageId(format!("skill://{kind}/{name}")),
        SkillAuthority::new(kind.clone(), kind.to_string()),
        name,
        "",
        SkillResourceId::new(format!("skill://{kind}/{name}/SKILL.md")),
    )
    .with_remote_plugin_id(Some("plugin_a".to_string()))
}
