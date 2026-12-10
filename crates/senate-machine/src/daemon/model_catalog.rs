//! Resolve a family only when its matches differ by numeric version alone.
use std::path::Path;

use crate::ipc::IpcError;

pub(super) async fn agy_models(program: &Path, cwd: &Path) -> Result<Vec<String>, IpcError> {
    let output = tokio::process::Command::new(program)
        .arg("models")
        .current_dir(cwd)
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), output)
        .await
        .map_err(|_| IpcError::internal("agy models timed out"))?
        .map_err(IpcError::internal)?;
    if !output.status.success() {
        return Err(IpcError::internal(format!(
            "agy models exited with {}",
            output.status
        )));
    }
    let stdout = std::str::from_utf8(&output.stdout).map_err(IpcError::internal)?;
    // agy also prints a progress banner. Only its ID<TAB>label rows are models.
    Ok(stdout
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(id, _)| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .collect())
}

fn segments(id: &str) -> impl Iterator<Item = &str> {
    id.split(['-', '_', '.']).filter(|part| !part.is_empty())
}

fn family_version(id: &str) -> (Vec<&str>, Vec<u64>) {
    let mut family = Vec::new();
    let mut version = Vec::new();
    let mut in_version = false;
    for segment in segments(id) {
        if let Ok(n) = segment.parse::<u64>() {
            if !in_version {
                family.push("");
            }
            version.push(n);
            in_version = true;
        } else {
            family.push(segment);
            in_version = false;
        }
    }
    (family, version)
}

pub(super) fn resolve(request: &str, mut catalog: Vec<String>) -> Result<String, IpcError> {
    if catalog.iter().any(|id| id == request) {
        return Ok(request.to_owned());
    }
    if catalog.is_empty() {
        return Err(IpcError::bad_request(format!(
            "no models available for {request:?}: runtime returned an empty catalog"
        )));
    }
    catalog.sort();
    catalog.dedup();
    let matches: Vec<_> = catalog
        .iter()
        .filter(|id| segments(id).any(|s| s == request))
        .collect();
    let Some(first) = matches.first() else {
        catalog.sort_by_cached_key(|id| {
            segments(id)
                .chain(std::iter::once(id.as_str()))
                .map(|s| strsim::damerau_levenshtein(s, request))
                .min()
        });
        catalog.truncate(5);
        return Err(IpcError::bad_request(format!(
            "unknown model {request:?}; close matches: {}",
            catalog.join(", ")
        )));
    };
    let (family, mut newest) = family_version(first);
    let mut best = *first;
    let mut tied = false;
    for id in matches.iter().skip(1) {
        let (other, version) = family_version(id);
        if other != family {
            tied = true;
            break;
        }
        match version.cmp(&newest) {
            std::cmp::Ordering::Greater => {
                best = id;
                newest = version;
                tied = false;
            }
            std::cmp::Ordering::Equal => tied = true,
            std::cmp::Ordering::Less => {}
        }
    }
    if tied {
        let candidates = matches
            .iter()
            .map(|id| id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(IpcError::bad_request(format!(
            "ambiguous model {request:?}; candidates: {candidates}"
        )));
    }
    Ok(best.clone())
}

/// What [`resolve_agy`] launches: the model variant, the effort it runs
/// at, and what was fitted to get there.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct AgyChoice {
    pub(super) model: String,
    pub(super) effort: Option<String>,
    pub(super) warning: Option<String>,
}

/// agy lists one model per effort (`gemini-4-carbon-high`) and takes
/// `--effort` only when it names the same variant as `--model`, or with a
/// family (`gemini-4-carbon`). Any other pair it refuses, and an
/// interactive agy then runs on its default model instead. So an effort
/// is folded into the model here: the variant of the requested model's
/// family with that effort; failing that, the variant with the nearest
/// effort the family offers ([`crate::host::nearest_effort`]); for a
/// model with no effort variants, the model alone, the effort dropped.
/// Each fallback names itself in `warning`.
pub(super) fn resolve_agy(
    request: &str,
    effort: Option<&str>,
    catalog: Vec<String>,
) -> Result<AgyChoice, IpcError> {
    let Some(effort) = effort else {
        return Ok(AgyChoice {
            model: resolve(request, catalog)?,
            effort: None,
            warning: None,
        });
    };
    let efforts = crate::host::EFFORT_LEVELS;
    let offered = |family: &str| -> Vec<&str> {
        efforts
            .iter()
            .copied()
            .filter(|e| catalog.iter().any(|id| *id == format!("{family}-{e}")))
            .collect()
    };
    let family_of = |id: &str| -> String {
        efforts
            .iter()
            .find_map(|e| id.strip_suffix(&format!("-{e}")))
            .unwrap_or(id)
            .to_owned()
    };
    // A variant agy lists stands as asked; any other name is resolved
    // among the families, so `carbon` names gemini-4-carbon rather than
    // being ambiguous between its effort variants.
    let model = if catalog.iter().any(|id| id == request) {
        request.to_owned()
    } else {
        let mut families: Vec<String> = catalog.iter().map(|id| family_of(id)).collect();
        families.sort();
        families.dedup();
        resolve(request, families)?
    };
    let family = family_of(&model);
    let family = family.as_str();
    let offered = offered(family);
    if offered.contains(&effort) {
        return Ok(AgyChoice {
            model: format!("{family}-{effort}"),
            effort: Some(effort.to_owned()),
            warning: None,
        });
    }
    Ok(match crate::host::nearest_effort(effort, &offered) {
        Some(applied) => AgyChoice {
            model: format!("{family}-{applied}"),
            effort: Some(applied.to_owned()),
            warning: Some(format!(
                "agy {family} has no effort {effort:?}; using {applied:?} (offers: {})",
                offered.join(", ")
            )),
        },
        None => AgyChoice {
            warning: Some(format!(
                "agy {model} takes no effort; dropped {effort:?}, it runs at its own default"
            )),
            model,
            effort: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_effort_folds_into_the_model() {
        let catalog = [
            "gemini-4-neon-medium",
            "gemini-4-neon-xhigh",
            "gemini-4-carbon-low",
            "gemini-4-carbon-high",
            "gemini-pro-orchestrator",
        ];
        let choose = |name, effort| {
            resolve_agy(
                name,
                effort,
                catalog.iter().map(|s| s.to_string()).collect(),
            )
        };
        let model = |name, effort| choose(name, effort).unwrap().model;
        // No effort: the model as resolved, unchanged.
        assert_eq!(
            choose("gemini-4-carbon-high", None).unwrap(),
            AgyChoice {
                model: "gemini-4-carbon-high".into(),
                effort: None,
                warning: None
            }
        );
        // The effort the variant already names, or a family with an effort.
        assert_eq!(
            choose("gemini-4-carbon-high", Some("high")).unwrap(),
            AgyChoice {
                model: "gemini-4-carbon-high".into(),
                effort: Some("high".into()),
                warning: None
            }
        );
        assert_eq!(model("gemini-4-carbon", Some("low")), "gemini-4-carbon-low");
        // A short name with an effort names the family, not one variant.
        assert_eq!(model("carbon", Some("high")), "gemini-4-carbon-high");
        assert_eq!(model("neon", Some("xhigh")), "gemini-4-neon-xhigh");
        // An effort overriding a profile's variant picks the sibling.
        assert_eq!(
            model("gemini-4-carbon-high", Some("low")),
            "gemini-4-carbon-low"
        );
        assert!(choose("gemini-4-argon", Some("high")).is_err());
    }

    #[test]
    fn agy_effort_a_family_lacks_falls_back_to_the_nearest_with_a_warning() {
        let catalog = [
            "gemini-4-neon-medium",
            "gemini-4-neon-xhigh",
            "gemini-4-carbon-low",
            "gemini-4-carbon-high",
            "gemini-pro-orchestrator",
        ];
        let choose = |name, effort| {
            resolve_agy(
                name,
                effort,
                catalog.iter().map(|s| s.to_string()).collect(),
            )
            .unwrap()
        };
        // carbon-high with max: agy would quietly run gemini-4-neon-medium
        // if asked; Senate runs carbon's highest variant and says so.
        let max = choose("gemini-4-carbon-high", Some("max"));
        assert_eq!(max.model, "gemini-4-carbon-high");
        assert_eq!(max.effort.as_deref(), Some("high"));
        let warning = max.warning.unwrap();
        assert!(
            warning.contains("gemini-4-carbon")
                && warning.contains("\"max\"")
                && warning.contains("using \"high\"")
                && warning.contains("low, high"),
            "{warning}"
        );
        // Between two variants: the next one up, never less than asked.
        let medium = choose("carbon", Some("medium"));
        assert_eq!(medium.model, "gemini-4-carbon-high");
        assert_eq!(medium.effort.as_deref(), Some("high"));
        let high = choose("neon", Some("high"));
        assert_eq!(high.model, "gemini-4-neon-xhigh");
        // Below the lowest: the lowest.
        assert_eq!(choose("neon", Some("low")).model, "gemini-4-neon-medium");
        // A model with no effort variants runs as named, the effort dropped.
        let none = choose("gemini-pro-orchestrator", Some("high"));
        assert_eq!(none.model, "gemini-pro-orchestrator");
        assert_eq!(none.effort, None);
        assert!(none.warning.unwrap().contains("takes no effort"));
    }

    #[test]
    fn family_resolution() {
        let choose =
            |name, ids: &[&str]| resolve(name, ids.iter().map(|s| s.to_string()).collect());
        let versions = ["gpt-6.2-astra", "gpt-6.10-astra", "gpt-6-astra"];
        assert_eq!(choose("astra", &versions).unwrap(), versions[1]);
        assert_eq!(choose(versions[0], &versions).unwrap(), versions[0]);
        assert_eq!(choose("astra", &["astra", versions[0]]).unwrap(), "astra");
        let unknown = choose("astr", &versions).unwrap_err().to_string();
        assert!(unknown.contains("unknown model") && unknown.contains(versions[0]));
        let ambiguous = choose("astra", &[versions[0], "gpt-7-astra-mini"])
            .unwrap_err()
            .to_string();
        assert!(ambiguous.contains(versions[0]) && ambiguous.contains("gpt-7-astra-mini"));
    }
}
