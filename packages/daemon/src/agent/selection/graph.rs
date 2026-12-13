use super::{
    Checkout, Choice, Filter, Focus, Plan, Reason,
    imports::{JS, Links, Packages},
};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use tokio_util::sync::CancellationToken;

const CHANGES: usize = u64::BITS as usize;
const MAX_EDGES: usize = 96_000;

fn extension(path: &str) -> &str {
    path.rsplit_once('.').map_or("", |(_, ext)| ext)
}

pub(super) fn source(path: &str) -> bool {
    matches!(extension(path), "rs" | "py")
        || JS.contains(&extension(path))
        || matches!(path.rsplit('/').next(), Some("Cargo.toml" | "package.json"))
}

fn stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

fn test_name(path: &str) -> Option<&str> {
    let name = stem(path);
    match extension(path) {
        "py" => name
            .strip_prefix("test_")
            .or_else(|| name.strip_suffix("_test")),
        "rs" if path.split('/').any(|part| part == "tests") => {
            Some(name.strip_suffix("_test").unwrap_or(name))
        }
        ext if JS.contains(&ext) => name
            .strip_suffix(".test")
            .or_else(|| name.strip_suffix(".spec"))
            .or_else(|| path.split('/').any(|p| p == "__tests__").then_some(name)),
        _ => None,
    }
}

fn npm_filter(tree: &Checkout, scripts: &[String]) -> Option<Filter> {
    let package: Value = serde_json::from_str(tree.sources.get("package.json")?).ok()?;
    scripts
        .iter()
        .filter_map(|script| {
            let runner = package["scripts"][script].as_str()?.trim();
            matches!(
                runner,
                "jest" | "vitest" | "vitest run" | "node --test" | "mocha"
            )
            .then_some((script, runner))
        })
        .min_by_key(|(script, _)| script.as_str() != "test")
        .map(|(script, runner)| Filter::Npm {
            script: script.clone(),
            runner: runner.into(),
        })
}

struct Candidate {
    test: Focus,
    coverage: u64,
    distance: usize,
    inferred: u64,
}

/// Each traversal records the shortest paths from tests back to one changed
/// module. Cycles, including Rust reexports, are visited once per change.
fn traverse(root: usize, dependents: &[Vec<usize>]) -> (Vec<usize>, Vec<usize>) {
    let mut previous = vec![usize::MAX; dependents.len()];
    let mut distance = vec![0; dependents.len()];
    let mut pending = VecDeque::from([root]);
    previous[root] = root;
    while let Some(module) = pending.pop_front() {
        for &caller in &dependents[module] {
            if previous[caller] == usize::MAX {
                previous[caller] = module;
                distance[caller] = distance[module] + 1;
                pending.push_back(caller);
            }
        }
    }
    (previous, distance)
}

fn cover(candidates: &BTreeMap<usize, Candidate>, limit: usize) -> Vec<usize> {
    let mut chosen = Vec::new();
    let mut covered = 0;
    while chosen.len() < limit {
        let Some((&id, best)) = candidates
            .iter()
            .filter(|(_, c)| c.coverage & !covered != 0)
            .min_by_key(|(_, c)| {
                (
                    std::cmp::Reverse((c.coverage & !covered).count_ones()),
                    c.inferred.count_ones(),
                    c.distance,
                )
            })
        else {
            break;
        };
        chosen.push(id);
        covered |= best.coverage;
    }
    // Greedy can leave a previously best choice wholly superseded later.
    for i in (0..chosen.len()).rev() {
        let rest = chosen
            .iter()
            .filter(|&&id| id != chosen[i])
            .fold(0, |mask, id| mask | candidates[id].coverage);
        if rest == covered {
            chosen.remove(i);
        }
    }
    chosen
}

pub(super) fn select(
    tree: Checkout,
    python: bool,
    scripts: &[String],
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Plan> {
    let mut partial = tree.partial || tree.changed.len() > CHANGES;
    let changes: Vec<_> = tree
        .changed
        .iter()
        .take(CHANGES)
        .map(String::as_str)
        .collect();
    let mut paths: Vec<_> = tree
        .sources
        .keys()
        .map(String::as_str)
        .chain(changes.iter().copied())
        .collect();
    paths.sort_unstable();
    paths.dedup();
    let index: HashMap<_, _> = paths
        .iter()
        .enumerate()
        .map(|(id, &path)| (path, id))
        .collect();
    let mut dependents = vec![Vec::new(); paths.len()];
    let mut edges = 0;
    let packages = Packages::new(&tree);
    let npm = npm_filter(&tree, scripts);
    let mut candidates = BTreeMap::new();
    for (id, &path) in paths.iter().enumerate() {
        ensure!(!cancel.is_cancelled(), "Canceled");
        let Some(code) = tree.sources.get(path) else {
            continue;
        };
        let mut links = Links {
            index: &index,
            edges: Vec::new(),
            partial: false,
        };
        let filter = match extension(path) {
            "rs" => {
                let unit = links.rust(path, code, &packages);
                packages.target(path, unit)
            }
            "py" => {
                links.python(path, code);
                (python && test_name(path).is_some()).then_some(Filter::Pytest)
            }
            ext if JS.contains(&ext) => {
                links.js(path, code);
                test_name(path).and(npm.as_ref()).cloned()
            }
            _ => continue,
        };
        partial |= links.partial;
        if let Some(filter) = filter {
            let test = Focus {
                file: path.to_owned(),
                filter,
            };
            if test.valid() {
                candidates.insert(
                    id,
                    Candidate {
                        test,
                        coverage: 0,
                        distance: 0,
                        inferred: 0,
                    },
                );
            } else {
                partial = true;
            }
        }
        links.edges.sort_unstable();
        links.edges.dedup();
        edges += links.edges.len();
        if edges > MAX_EDGES {
            partial = true;
            break;
        }
        for target in links.edges {
            dependents[target].push(id);
        }
    }
    let mut routes = Vec::with_capacity(changes.len());
    for (bit, &path) in changes.iter().enumerate() {
        ensure!(!cancel.is_cancelled(), "Canceled");
        let (previous, distance) = traverse(index[path], &dependents);
        let mut matched = false;
        for (&id, test) in &mut candidates {
            if previous[id] != usize::MAX {
                test.coverage |= 1 << bit;
                test.distance += distance[id];
                matched = true;
            }
        }
        // A filename match is a last resort, never an edge that propagates to
        // another module. Ambiguous source or test names stay uncovered.
        let ext = extension(path);
        let same_language = |file: &str| {
            extension(file) == ext || (JS.contains(&ext) && JS.contains(&extension(file)))
        };
        if !matched
            && source(path)
            && test_name(path).is_none()
            && !paths.iter().any(|&other| {
                other != path
                    && same_language(other)
                    && stem(other) == stem(path)
                    && test_name(other).is_none()
            })
        {
            let mut matches = candidates.iter_mut().filter(|(_, c)| {
                same_language(&c.test.file) && test_name(&c.test.file) == Some(stem(path))
            });
            if let Some((_, candidate)) = matches.next()
                && matches.next().is_none()
            {
                candidate.inferred |= 1 << bit;
                candidate.coverage |= 1 << bit;
            }
        }
        routes.push(previous);
    }
    let chosen = cover(&candidates, limit);
    let total = candidates.len();
    let mut selected = Vec::with_capacity(chosen.len());
    let mut covered = 0;
    for id in chosen {
        let candidate = candidates.remove(&id).unwrap();
        let mut reasons = Vec::new();
        for (bit, &path) in changes.iter().enumerate() {
            let mask = 1 << bit;
            if candidate.coverage & !covered & mask == 0 {
                continue;
            }
            let inferred = candidate.inferred & mask != 0;
            let mut chain = vec![paths[id].to_owned()];
            if inferred {
                chain.push(path.to_owned());
            } else {
                let mut at = id;
                while paths[at] != path {
                    at = routes[bit][at];
                    if chain.len() == 5 && paths[at] != path {
                        chain.push("…".into());
                        chain.push(path.to_owned());
                        break;
                    }
                    chain.push(paths[at].to_owned());
                }
            }
            reasons.push(Reason { chain, inferred });
        }
        covered |= candidate.coverage;
        selected.push(Choice {
            command: candidate.test.command(),
            test: candidate.test,
            reasons,
        });
    }
    let gaps = changes
        .iter()
        .enumerate()
        .filter(|(bit, _)| covered & (1 << bit) == 0)
        .map(|(_, &path)| path.into())
        .collect();
    Ok(Plan {
        revision: tree.revision,
        selected,
        candidates: total,
        changed: tree.changed.len(),
        partial,
        gaps,
    })
}
