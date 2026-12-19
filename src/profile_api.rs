use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use bot_core::{install_embedded_agent_profiles, install_embedded_model_profiles};

use crate::{
    runtime_config::{write_channels_config_at, write_runtime_config_at, RuntimeConfig},
    ApplicationProfileManifest, ChannelsConfig, ProfileCapabilities, ProfileConfigRefs,
    ProfileEndpoint, ProfileInstanceStatus, ProfileRegistry, ProfileResourceRefs, ProfileStateRefs,
    RegisteredProfile, ResolvedApplicationProfile, PROFILE_SCHEMA_VERSION,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceProfileCreateInput {
    pub workspace: PathBuf,
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub intents: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceProfilePatch {
    pub name: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub intents: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceProfileBinding {
    pub profile_key: String,
    pub alias: String,
    pub manifest_path: PathBuf,
    pub workspace: PathBuf,
    pub created: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileSummary {
    pub key: String,
    pub alias: Option<String>,
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub manifest_path: Option<PathBuf>,
    pub endpoint_kind: &'static str,
    pub tags: Vec<String>,
    pub intents: Vec<String>,
    pub channels: Vec<String>,
    pub valid: bool,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileDetails {
    #[serde(flatten)]
    pub summary: ProfileSummary,
    pub workspace: Option<PathBuf>,
    pub data_dir: PathBuf,
    pub config: BTreeMap<String, PathBuf>,
    pub resources: BTreeMap<String, Vec<PathBuf>>,
    pub state: BTreeMap<String, PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileCheckReport {
    pub valid: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

/// Typed profile operations shared by CLI embeddings and desktop hosts.
pub struct ProfileService {
    data_root: PathBuf,
}

impl ProfileService {
    /// Profiles found in the data root but not yet registered.
    pub fn discovered(&self) -> anyhow::Result<Vec<ProfileSummary>> {
        let registry = ProfileRegistry::load(&self.data_root)?;
        let registered: BTreeSet<PathBuf> = registry.entries().iter().map(|entry| entry.manifest_path.clone()).collect();
        let mut rows = Vec::new();
        for profile in crate::instance_profile::discover_profiles_in_data_root(&self.data_root)? {
            let Some(path) = profile.manifest_path.as_ref() else { continue };
            if registered.contains(path) { continue; }
            let key = path.to_string_lossy().into_owned();
            rows.push(self.summary_for(&key, None, Ok(profile)));
        }
        Ok(rows)
    }

    pub fn new(data_root: impl Into<PathBuf>) -> Self {
        Self {
            data_root: data_root.into(),
        }
    }

    pub fn list(&self) -> anyhow::Result<Vec<ProfileSummary>> {
        let registry = ProfileRegistry::load(&self.data_root)?;
        let mut rows = vec![self.summary_for("default", None, registry.resolve("default"))];
        rows.extend(registry.entries().iter().map(|entry| {
            self.summary_for(
                &format!("@{}", entry.alias),
                Some(entry.alias.clone()),
                registry.resolve(&format!("@{}", entry.alias)),
            )
        }));
        let duplicate_ids = rows.iter().filter(|row| row.valid).fold(
            BTreeMap::<String, usize>::new(),
            |mut counts, row| {
                *counts.entry(row.id.clone()).or_default() += 1;
                counts
            },
        );
        for row in &mut rows {
            if duplicate_ids.get(&row.id).copied().unwrap_or(0) > 1 {
                row.valid = false;
                row.errors
                    .push(format!("duplicate registered profile id `{}`", row.id));
            }
        }
        Ok(rows)
    }

    pub fn find(
        &self,
        query: &str,
        tags: &[String],
        intents: &[String],
        channels: &[String],
    ) -> anyhow::Result<Vec<ProfileSummary>> {
        let needle = query.trim().to_ascii_lowercase();
        Ok(self
            .list()?
            .into_iter()
            .filter(|profile| {
                (needle.is_empty()
                    || [
                        profile.key.as_str(),
                        profile.id.as_str(),
                        profile.name.as_str(),
                        profile.description.as_deref().unwrap_or(""),
                    ]
                    .iter()
                    .any(|value| value.to_ascii_lowercase().contains(&needle)))
                    && contains_all(&profile.tags, tags)
                    && contains_all(&profile.intents, intents)
                    && contains_all(&profile.channels, channels)
            })
            .collect())
    }

    pub fn resolve(&self, reference: &str) -> anyhow::Result<ResolvedApplicationProfile> {
        ProfileRegistry::load(&self.data_root)?.resolve(reference)
    }

    pub fn details(&self, reference: &str) -> anyhow::Result<ProfileDetails> {
        let registry = ProfileRegistry::load(&self.data_root)?;
        let profile = registry.resolve(reference)?;
        let alias = registry
            .registration_for_path(profile.manifest_path.as_deref().unwrap_or(Path::new("")))
            .map(|entry| entry.alias.clone());
        let summary = self.summary_for(reference, alias, Ok(profile.clone()));
        let mut config = BTreeMap::new();
        config.insert("runtime".into(), profile.runtime_config.clone());
        config.insert("channels".into(), profile.channels_config.clone());
        let mut resources = BTreeMap::new();
        resources.insert("agents".into(), vec![profile.agents_dir.clone()]);
        resources.insert("models".into(), vec![profile.models_dir.clone()]);
        resources.insert("skills".into(), profile.skills_dirs.clone());
        resources.insert("workflows".into(), vec![profile.workflows_dir.clone()]);
        let state = BTreeMap::from([
            ("sessions".into(), profile.sessions_path.clone()),
            ("memory".into(), profile.memory_dir.clone()),
            ("users".into(), profile.users_path.clone()),
            ("tasks".into(), profile.tasks_dir.clone()),
        ]);
        Ok(ProfileDetails {
            summary,
            workspace: profile.workspace,
            data_dir: profile.data_dir,
            config,
            resources,
            state,
        })
    }

    pub fn check(&self, reference: &str) -> ProfileCheckReport {
        match self.details(reference) {
            Err(error) => ProfileCheckReport {
                valid: false,
                errors: vec![format!("{error:#}")],
                warnings: Vec::new(),
            },
            Ok(details) => {
                let mut errors = Vec::new();
                let mut warnings = Vec::new();
                for (kind, paths) in &details.resources {
                    for path in paths {
                        if !path.exists() {
                            warnings
                                .push(format!("{kind} path does not exist: {}", path.display()));
                        }
                    }
                }
                if let Some(parent) = details.state.get("sessions").and_then(|path| path.parent()) {
                    if parent.exists()
                        && parent
                            .metadata()
                            .map(|m| m.permissions().readonly())
                            .unwrap_or(false)
                    {
                        errors.push(format!(
                            "state directory is read-only: {}",
                            parent.display()
                        ));
                    }
                }
                ProfileCheckReport {
                    valid: errors.is_empty(),
                    errors,
                    warnings,
                }
            }
        }
    }

    pub fn register(
        &self,
        path: &Path,
        alias: Option<&str>,
        replace: bool,
    ) -> anyhow::Result<RegisteredProfile> {
        ProfileRegistry::load(&self.data_root)?.register(path, alias, replace)
    }

    pub fn unregister(&self, reference: &str) -> anyhow::Result<RegisteredProfile> {
        ProfileRegistry::load(&self.data_root)?.unregister(reference)
    }

    /// Create a complete remi-cat Profile inside `<workspace>/.remi-cat` and
    /// register it. Existing manifests are never overwritten.
    pub fn create_workspace_profile(
        &self,
        input: WorkspaceProfileCreateInput,
    ) -> anyhow::Result<WorkspaceProfileBinding> {
        anyhow::ensure!(
            input.workspace.is_dir(),
            "workspace directory does not exist: {}",
            input.workspace.display()
        );
        let workspace = canonical_or_absolute(&input.workspace)?;
        let profile_dir = workspace.join(".remi-cat");
        let manifest_path = profile_dir.join("profile.yaml");
        anyhow::ensure!(
            !manifest_path.exists(),
            "PROFILE_EXISTS: {} already exists; adopt it instead",
            manifest_path.display()
        );
        std::fs::create_dir_all(&profile_dir)?;

        let registry = ProfileRegistry::load(&self.data_root)?;
        let base = slug(
            workspace
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("workspace"),
        );
        let id = format!("workspace.{base}.{:08x}", stable_path_hash(&workspace));
        anyhow::ensure!(
            !registry.entries().iter().any(|entry| {
                registry
                    .resolve(&format!("@{}", entry.alias))
                    .map(|profile| profile.manifest.id == id)
                    .unwrap_or(false)
            }),
            "duplicate registered profile id `{id}`"
        );
        let alias = available_alias(&registry, &base);
        let name = input
            .name
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| {
                workspace
                    .file_name()
                    .and_then(|v| v.to_str())
                    .unwrap_or("Workspace")
                    .to_string()
            });
        let manifest = ApplicationProfileManifest {
            schema_version: PROFILE_SCHEMA_VERSION,
            id,
            name,
            description: input.description.filter(|value| !value.trim().is_empty()),
            version: None,
            workspace: Some(PathBuf::from("..")),
            config: ProfileConfigRefs {
                runtime: Some("runtime.yaml".into()),
                channels: Some("channels.yaml".into()),
            },
            resources: ProfileResourceRefs {
                agents: Some("agents".into()),
                models: Some("models".into()),
                skills: vec!["skills".into()],
                workflows: Some("workflows".into()),
            },
            state: ProfileStateRefs {
                data: Some("state".into()),
                sessions: Some("state/sessions.json".into()),
                memory: Some("state/memory".into()),
                users: Some("state/users.json".into()),
                tasks: Some("state/tool_tasks".into()),
            },
            capabilities: ProfileCapabilities {
                tags: normalized_values(input.tags, &["workspace"]),
                intents: normalized_values(input.intents, &[]),
                channels: vec!["a2a".into(), "tui".into(), "web".into(), "acp".into()],
            },
            endpoint: ProfileEndpoint::Local {
                command: "remi-cat --profile \"${PROFILE_DIR}/profile.yaml\" a2a stdio".into(),
            },
        };
        write_atomic_yaml(&manifest_path, &manifest)?;
        let resolved = ResolvedApplicationProfile::from_manifest(&manifest_path)?;
        install_embedded_agent_profiles(&resolved.agents_dir)?;
        install_embedded_model_profiles(&resolved.models_dir)?;
        for directory in &resolved.skills_dirs {
            std::fs::create_dir_all(directory)?;
        }
        std::fs::create_dir_all(&resolved.workflows_dir)?;
        let runtime = RuntimeConfig::default_for(&resolved.data_dir);
        write_runtime_config_at(&resolved.runtime_config, &runtime)?;
        write_channels_config_at(
            &resolved.channels_config,
            &ChannelsConfig::from_legacy(&runtime.im),
        )?;
        merge_profile_gitignore(&profile_dir)?;
        self.ensure_profile_conflicts_absent(&resolved, None)?;
        let registered = self.register(&manifest_path, Some(&alias), false)?;
        Ok(WorkspaceProfileBinding {
            profile_key: format!("@{}", registered.alias),
            alias: registered.alias,
            manifest_path,
            workspace,
            created: true,
        })
    }

    pub fn adopt_workspace_profile(
        &self,
        workspace: &Path,
    ) -> anyhow::Result<WorkspaceProfileBinding> {
        let workspace = canonical_or_absolute(workspace)?;
        let manifest_path = workspace.join(".remi-cat/profile.yaml");
        anyhow::ensure!(
            manifest_path.is_file(),
            "workspace Profile does not exist: {}",
            manifest_path.display()
        );
        let resolved = ResolvedApplicationProfile::from_manifest(&manifest_path)?;
        let declared = resolved
            .workspace
            .as_deref()
            .map(canonical_or_absolute)
            .transpose()?;
        anyhow::ensure!(
            declared.as_deref() == Some(workspace.as_path()),
            "Profile workspace does not resolve to {}",
            workspace.display()
        );
        let registry = ProfileRegistry::load(&self.data_root)?;
        if let Some(entry) = registry.registration_for_path(&manifest_path) {
            return Ok(WorkspaceProfileBinding {
                profile_key: format!("@{}", entry.alias),
                alias: entry.alias.clone(),
                manifest_path,
                workspace,
                created: false,
            });
        }
        self.ensure_profile_conflicts_absent(&resolved, None)?;
        let registry = ProfileRegistry::load(&self.data_root)?;
        let alias = available_alias(&registry, &slug(&resolved.manifest.name));
        let registered = self.register(&manifest_path, Some(&alias), false)?;
        Ok(WorkspaceProfileBinding {
            profile_key: format!("@{}", registered.alias),
            alias: registered.alias,
            manifest_path,
            workspace,
            created: false,
        })
    }

    pub fn update_workspace_profile(
        &self,
        reference: &str,
        patch: WorkspaceProfilePatch,
    ) -> anyhow::Result<ProfileDetails> {
        let resolved = self.resolve(reference)?;
        let path = resolved
            .manifest_path
            .ok_or_else(|| anyhow::anyhow!("builtin Profile cannot be edited"))?;
        let mut manifest = resolved.manifest;
        if let Some(name) = patch.name {
            anyhow::ensure!(!name.trim().is_empty(), "Profile name must not be empty");
            manifest.name = name.trim().to_string();
        }
        if let Some(description) = patch.description {
            manifest.description =
                (!description.trim().is_empty()).then(|| description.trim().to_string());
        }
        if let Some(tags) = patch.tags {
            manifest.capabilities.tags = normalized_values(tags, &[]);
        }
        if let Some(intents) = patch.intents {
            manifest.capabilities.intents = normalized_values(intents, &[]);
        }
        write_atomic_yaml(&path, &manifest)?;
        ResolvedApplicationProfile::from_manifest(&path)?;
        self.details(reference)
    }

    pub fn instance_status(
        &self,
        reference: Option<&str>,
        instance: Option<&str>,
        all: bool,
    ) -> anyhow::Result<Vec<ProfileInstanceStatus>> {
        let registry = ProfileRegistry::load(&self.data_root)?;
        crate::profile_instance::status(&self.data_root, &registry, reference, instance, all)
    }

    /// Read persisted sessions without opening an Application runtime.
    pub fn sessions_snapshot(&self, reference: &str) -> anyhow::Result<Vec<crate::Session>> {
        let profile = self.resolve(reference)?;
        Ok(crate::session::SessionRuntime::load_path(profile.sessions_path)?.list())
    }

    fn summary_for(
        &self,
        key: &str,
        alias: Option<String>,
        profile: anyhow::Result<ResolvedApplicationProfile>,
    ) -> ProfileSummary {
        match profile {
            Ok(profile) => ProfileSummary {
                key: key.into(),
                alias,
                id: profile.manifest.id,
                name: profile.manifest.name,
                description: profile.manifest.description,
                manifest_path: profile.manifest_path,
                endpoint_kind: match profile.endpoint {
                    ProfileEndpoint::Local { .. } => "local",
                    ProfileEndpoint::Remote { .. } => "remote",
                },
                tags: profile.manifest.capabilities.tags,
                intents: profile.manifest.capabilities.intents,
                channels: profile.manifest.capabilities.channels,
                valid: true,
                errors: Vec::new(),
            },
            Err(error) => ProfileSummary {
                key: key.into(),
                alias,
                id: String::new(),
                name: key.into(),
                description: None,
                manifest_path: None,
                endpoint_kind: "unknown",
                tags: Vec::new(),
                intents: Vec::new(),
                channels: Vec::new(),
                valid: false,
                errors: vec![format!("{error:#}")],
            },
        }
    }
}

impl ProfileService {
    fn ensure_profile_conflicts_absent(
        &self,
        candidate: &ResolvedApplicationProfile,
        except: Option<&Path>,
    ) -> anyhow::Result<()> {
        let registry = ProfileRegistry::load(&self.data_root)?;
        let candidate_state = profile_state_paths(candidate);
        for entry in registry.entries() {
            let profile = registry.resolve(&format!("@{}", entry.alias))?;
            if except.is_some_and(|path| profile.manifest_path.as_deref() == Some(path)) {
                continue;
            }
            anyhow::ensure!(
                profile.manifest.id != candidate.manifest.id,
                "duplicate registered profile id `{}`",
                candidate.manifest.id
            );
            for path in profile_state_paths(&profile) {
                anyhow::ensure!(
                    !candidate_state.contains(&path),
                    "Profile state path conflicts with @{}: {}",
                    entry.alias,
                    path.display()
                );
            }
        }
        Ok(())
    }
}

fn canonical_or_absolute(path: &Path) -> anyhow::Result<PathBuf> {
    if let Ok(path) = path.canonicalize() {
        return Ok(path);
    }
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Ok(std::env::current_dir()?.join(path))
}

fn slug(value: &str) -> String {
    let mut output = value
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect::<String>();
    while output.contains("--") {
        output = output.replace("--", "-");
    }
    let output = output.trim_matches('-');
    if output.is_empty() {
        "workspace".into()
    } else {
        output.into()
    }
}

fn stable_path_hash(path: &Path) -> u32 {
    path.to_string_lossy()
        .bytes()
        .fold(0x811c9dc5u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x01000193)
        })
}

fn available_alias(registry: &ProfileRegistry, base: &str) -> String {
    let used = registry
        .entries()
        .iter()
        .map(|entry| entry.alias.as_str())
        .collect::<BTreeSet<_>>();
    if !used.contains(base) {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|value| !used.contains(value.as_str()))
        .unwrap()
}

fn normalized_values(values: Vec<String>, fallback: &[&str]) -> Vec<String> {
    let mut values = values
        .into_iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if values.is_empty() {
        values.extend(fallback.iter().map(|v| (*v).to_string()));
    }
    values
}

fn profile_state_paths(profile: &ResolvedApplicationProfile) -> BTreeSet<PathBuf> {
    [
        &profile.sessions_path,
        &profile.memory_dir,
        &profile.users_path,
        &profile.tasks_dir,
    ]
    .into_iter()
    .map(|path| path.canonicalize().unwrap_or_else(|_| path.clone()))
    .collect()
}

fn write_atomic_yaml(path: &Path, manifest: &ApplicationProfileManifest) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Profile path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".profile.yaml.{}.tmp", std::process::id()));
    std::fs::write(&temporary, serde_yaml::to_string(manifest)?)?;
    crate::atomic_file::replace(&temporary, path)?;
    Ok(())
}

fn merge_profile_gitignore(profile_dir: &Path) -> anyhow::Result<()> {
    let path = profile_dir.join(".gitignore");
    let mut lines = if path.exists() {
        std::fs::read_to_string(&path)?
    } else {
        String::new()
    };
    for entry in ["state/", "logs/", "publisher/"] {
        if !lines.lines().any(|line| line.trim() == entry) {
            if !lines.is_empty() && !lines.ends_with('\n') {
                lines.push('\n');
            }
            lines.push_str(entry);
            lines.push('\n');
        }
    }
    std::fs::write(path, lines)?;
    Ok(())
}

fn contains_all(values: &[String], filters: &[String]) -> bool {
    let values = values
        .iter()
        .map(|value| value.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    filters
        .iter()
        .all(|filter| values.contains(&filter.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::{ProfileService, WorkspaceProfileCreateInput, WorkspaceProfilePatch};
    use std::fs;

    #[test]
    fn discovered_profile_is_available_until_adopted() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("profiles").join("travel");
        fs::create_dir_all(&directory).unwrap();
        let manifest = directory.join("profile.yaml");
        fs::write(&manifest, "schema_version: 1\nid: test.travel\nname: Travel\nendpoint:\n  type: local\n  command: remi-cat a2a stdio\n").unwrap();
        let service = ProfileService::new(root.path());
        let found = service.discovered().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].manifest_path.as_deref(), Some(manifest.as_path()));
        service.register(&manifest, Some("travel"), false).unwrap();
        assert!(service.discovered().unwrap().is_empty());
        assert!(service.list().unwrap().iter().any(|row| row.key == "@travel"));
    }

    #[test]
    fn typed_profile_service_registers_filters_and_unregisters_without_deleting_manifest() {
        let root = tempfile::tempdir().unwrap();
        let profile_dir = tempfile::tempdir().unwrap();
        let manifest = profile_dir.path().join("profile.yaml");
        fs::write(&manifest, "schema_version: 1\nid: test.writer\nname: Writer\ndescription: Writes text\ncapabilities:\n  tags: [content]\n  intents: [write]\n  channels: [a2a]\nendpoint:\n  type: local\n  command: remi-cat --profile \"${PROFILE}\" a2a stdio\n").unwrap();
        let service = ProfileService::new(root.path());
        let registered = service.register(&manifest, Some("writer"), false).unwrap();
        assert_eq!(registered.alias, "writer");
        let matches = service
            .find(
                "write",
                &["content".into()],
                &["write".into()],
                &["a2a".into()],
            )
            .unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].key, "@writer");
        let details = service.details("@writer").unwrap();
        assert_eq!(details.summary.id, "test.writer");
        service.unregister("@writer").unwrap();
        assert!(manifest.exists());
        assert!(service
            .list()
            .unwrap()
            .iter()
            .all(|item| item.key != "@writer"));
    }

    #[test]
    fn creates_adopts_and_updates_workspace_profile_without_deleting_files() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let service = ProfileService::new(root.path());
        let binding = service
            .create_workspace_profile(WorkspaceProfileCreateInput {
                workspace: workspace.path().to_path_buf(),
                name: Some("Workspace Agent".into()),
                description: Some("Initial".into()),
                tags: vec!["code".into()],
                intents: vec!["review".into()],
            })
            .unwrap();
        assert!(binding.created);
        assert!(binding.manifest_path.is_file());
        let details = service.details(&binding.profile_key).unwrap();
        assert_eq!(
            details.workspace.unwrap().canonicalize().unwrap(),
            workspace.path().canonicalize().unwrap()
        );
        assert!(details.state["sessions"].starts_with(workspace.path().join(".remi-cat/state")));
        assert!(workspace.path().join(".remi-cat/agents").is_dir());
        assert!(workspace.path().join(".remi-cat/models").is_dir());
        assert!(workspace.path().join(".remi-cat/.gitignore").is_file());

        service
            .update_workspace_profile(
                &binding.profile_key,
                WorkspaceProfilePatch {
                    name: Some("Renamed".into()),
                    description: Some(String::new()),
                    tags: Some(vec!["rust".into(), "rust".into()]),
                    intents: Some(vec!["build".into()]),
                },
            )
            .unwrap();
        let updated = service.details(&binding.profile_key).unwrap();
        assert_eq!(updated.summary.name, "Renamed");
        assert_eq!(updated.summary.description, None);
        assert_eq!(updated.summary.tags, vec!["rust"]);

        service.unregister(&binding.profile_key).unwrap();
        assert!(binding.manifest_path.exists());
        let adopted = service.adopt_workspace_profile(workspace.path()).unwrap();
        assert!(!adopted.created);
        assert_eq!(adopted.workspace, workspace.path().canonicalize().unwrap());
    }

    #[test]
    fn refuses_to_overwrite_an_existing_workspace_manifest() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".remi-cat")).unwrap();
        std::fs::write(workspace.path().join(".remi-cat/profile.yaml"), "owned").unwrap();
        let error = ProfileService::new(root.path())
            .create_workspace_profile(WorkspaceProfileCreateInput {
                workspace: workspace.path().to_path_buf(),
                name: None,
                description: None,
                tags: vec![],
                intents: vec![],
            })
            .unwrap_err();
        assert!(error.to_string().contains("PROFILE_EXISTS"));
        assert_eq!(
            std::fs::read_to_string(workspace.path().join(".remi-cat/profile.yaml")).unwrap(),
            "owned"
        );
    }
}
