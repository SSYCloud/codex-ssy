//! Connector-free installs invalidate a warmed cloud skill catalog before the next inference.

use super::*;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_skills_extension::SkillProvider;
use codex_skills_extension::catalog::SkillAuthority;
use codex_skills_extension::catalog::SkillCatalog;
use codex_skills_extension::catalog::SkillCatalogEntry;
use codex_skills_extension::catalog::SkillPackageId;
use codex_skills_extension::catalog::SkillProviderError;
use codex_skills_extension::catalog::SkillReadResult;
use codex_skills_extension::catalog::SkillResourceId;
use codex_skills_extension::catalog::SkillSearchResult;
use codex_skills_extension::catalog::SkillSourceKind;
use codex_skills_extension::provider::SkillListQuery;
use codex_skills_extension::provider::SkillProviderFuture;
use codex_skills_extension::provider::SkillReadRequest;
use codex_skills_extension::provider::SkillSearchRequest;
use std::sync::atomic::AtomicUsize;

const SKILL_DESCRIPTION: &str = "Plan a week using the newly installed Calendar skill.";

#[derive(Default)]
struct InstallableCloudSkillProvider {
    installed: AtomicBool,
    lists: AtomicUsize,
}

impl SkillProvider for InstallableCloudSkillProvider {
    fn list<'a>(&'a self, _query: SkillListQuery<'a>) -> SkillProviderFuture<'a, SkillCatalog> {
        Box::pin(async move {
            self.lists.fetch_add(1, Ordering::SeqCst);
            let entries = if self.installed.load(Ordering::SeqCst) {
                vec![
                    SkillCatalogEntry::new(
                        SkillPackageId("skill://calendar/plan-week".to_string()),
                        SkillAuthority::new(SkillSourceKind::Cloud, CODEX_APPS_MCP_SERVER_NAME),
                        "calendar:plan-week",
                        SKILL_DESCRIPTION,
                        SkillResourceId::new("skill://calendar/plan-week/SKILL.md"),
                    )
                    .with_display_path("skill://calendar/plan-week")
                    .with_alias_root("skill://calendar"),
                ]
            } else {
                Vec::new()
            };
            Ok(SkillCatalog {
                is_partial: false,
                entries,
                warnings: Vec::new(),
            })
        })
    }

    fn read<'a>(
        &'a self,
        _request: SkillReadRequest<'a>,
    ) -> SkillProviderFuture<'a, SkillReadResult> {
        Box::pin(async { Err(SkillProviderError::new("this test only discovers skills")) })
    }

    fn search(&self, _request: SkillSearchRequest) -> SkillProviderFuture<'_, SkillSearchResult> {
        Box::pin(async { Ok(SkillSearchResult::default()) })
    }
}
