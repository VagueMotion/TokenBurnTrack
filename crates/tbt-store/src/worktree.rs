//! Maps a path to the root of the git repository it belongs to, so a session run in
//! a subdirectory or a worktree counts toward the main checkout's project.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Resolves paths to repository roots. Roots seen while they still exist are
/// collected in `learned`, so the caller can record them and resolve the same
/// paths after the repository or worktree is deleted.
pub(crate) struct Resolver {
    recorded: BTreeMap<String, String>,
    home: Option<PathBuf>,
    spellings: BTreeMap<PathBuf, String>,
    listed: Vec<(PathBuf, String)>,
    named: BTreeMap<PathBuf, String>,
    pub(crate) learned: BTreeMap<String, String>,
}

struct Match {
    root: PathBuf,
    target: PathBuf,
    learn: bool,
}

/// Bounds re-resolution, e.g. a Claude Code worktree inside another worktree.
const MAX_HOPS: usize = 4;

impl Resolver {
    pub(crate) fn new(
        recorded: impl IntoIterator<Item = (String, String)>,
        projects: impl IntoIterator<Item = String>,
        home: Option<PathBuf>,
    ) -> Self {
        let mut resolver = Resolver {
            recorded: recorded.into_iter().collect(),
            home: home.map(|h| canonical_lossy(&h)),
            spellings: BTreeMap::new(),
            listed: Vec::new(),
            named: BTreeMap::new(),
            learned: BTreeMap::new(),
        };
        for project in projects {
            resolver.add_project(&project);
        }
        resolver
    }

    pub(crate) fn match_names(&mut self, roots: impl IntoIterator<Item = String>) {
        for root in roots {
            let path = Path::new(&root);
            let real = canonical_lossy(path);
            if tool_layout(path).is_none() && tool_layout(&real).is_none() {
                self.named.insert(real, root);
            }
        }
    }

    fn add_project(&mut self, project: &str) {
        let path = Path::new(project);
        let real = canonical_lossy(path);
        self.listed
            .extend(linked_worktrees(path).map(|wt| (wt, project.to_owned())));
        let better = self
            .spellings
            .get(&real)
            .is_none_or(|old| path == real || (Path::new(old) != real && project < old.as_str()));
        if better {
            self.spellings.insert(real, project.to_owned());
        }
    }

    /// The root of the repository `path` belongs to: the main checkout for a
    /// worktree. `None` when `path` is that root itself, or in no known repository.
    pub(crate) fn repo_root(&mut self, path: &str) -> Option<String> {
        let mut current = path.to_owned();
        for _ in 0..MAX_HOPS {
            match self.step(&current) {
                Some(next) if next != current => current = next,
                _ => break,
            }
        }
        (current != path).then_some(current)
    }

    fn step(&mut self, path: &str) -> Option<String> {
        let typed = Path::new(path);
        if !typed.has_root() {
            return None;
        }
        let real = canonical_lossy(typed);
        let missing = !typed.exists();
        let best = self
            .matches(typed, &real, missing)
            .into_iter()
            .filter(|m| real.starts_with(&m.root) && !self.is_home(&real, m))
            .min_by_key(|m| Reverse(m.root.components().count()));
        let found = match best {
            Some(m) => m,
            None if missing => self.by_name(typed, &real)?,
            None => return None,
        };

        let target = canonical_lossy(&found.target);
        let main = match self.spellings.get(&target) {
            Some(stored) => stored.clone(),
            None => as_typed(typed, &target)
                .unwrap_or(&found.target)
                .to_str()?
                .to_owned(),
        };
        if found.learn {
            self.learn(&found.root, &main);
            if let Some(spelling) = as_typed(typed, &found.root) {
                self.learn(spelling, &main);
            }
        }
        Some(main)
    }

    fn matches(&self, typed: &Path, real: &Path, missing: bool) -> Vec<Match> {
        let mut found = Vec::new();
        found.extend(live_root(real, self.home.as_deref()));

        let mut plain = Vec::new();
        for (path, main) in &self.recorded {
            if !typed.starts_with(path) && !real.starts_with(path) {
                continue;
            }
            let root = canonical_lossy(Path::new(path));
            let same_dir = canonical_lossy(Path::new(main)) == root;
            if same_dir && root.exists() && !root.join(".git").exists() {
                continue;
            }
            let m = Match {
                root,
                target: main.into(),
                learn: false,
            };
            if path != main {
                found.push(m);
            } else if missing {
                plain.push(m);
            }
        }

        found.extend(plain);
        let listed = self.listed.iter().filter(|(wt, main)| {
            real.starts_with(wt)
                && !self.listed.iter().any(|(other_wt, other)| {
                    other_wt == wt
                        && canonical_lossy(Path::new(other)) != canonical_lossy(Path::new(main))
                })
        });
        found.extend(listed.map(|(wt, main)| Match {
            root: wt.clone(),
            target: main.into(),
            learn: true,
        }));
        found.extend([real, typed].into_iter().filter_map(claude_layout));
        found
    }

    fn is_home(&self, real: &Path, m: &Match) -> bool {
        self.home.as_ref().is_some_and(|home| {
            canonical_lossy(&m.target) == *home
                || (real.starts_with(home) && home.starts_with(&m.root))
        })
    }

    fn by_name(&self, typed: &Path, real: &Path) -> Option<Match> {
        let (root, name) = [typed, real].into_iter().find_map(tool_layout)?;
        if root.exists() {
            return None;
        }
        let mut candidates = self.named.iter().filter(|(dir, spelling)| {
            dir.file_name() == Some(name.as_os_str())
                || Path::new(spelling).file_name() == Some(name.as_os_str())
        });
        let (dir, main) = candidates.next()?;
        if candidates.next().is_some() {
            return None;
        }
        let live = live_root(dir, self.home.as_deref())?;
        (live.root == *dir && canonical_lossy(&live.target) == *dir).then(|| Match {
            root: canonical_lossy(&root),
            target: main.into(),
            learn: true,
        })
    }

    fn learn(&mut self, path: &Path, main: &str) {
        let Some(path) = path.to_str() else { return };
        if self.recorded.get(path).is_none_or(|known| known != main) {
            self.recorded.insert(path.to_owned(), main.to_owned());
            self.learned.insert(path.to_owned(), main.to_owned());
        }
    }
}

fn live_root(real: &Path, home: Option<&Path>) -> Option<Match> {
    let (root, meta) = real
        .ancestors()
        .take_while(|dir| Some(*dir) != home)
        .find_map(|dir| Some((dir, fs::metadata(dir.join(".git")).ok()?)))?;
    let dotgit = root.join(".git");
    let target = if meta.is_dir() {
        fs::symlink_metadata(dotgit.join("HEAD")).ok()?;
        root.to_path_buf()
    } else {
        let text = fs::read_to_string(&dotgit).ok()?;
        let gitdir = Path::new(text.lines().next()?.strip_prefix("gitdir:")?.trim());
        if gitdir.has_root() && !gitdir.is_absolute() {
            return None;
        }
        let gitdir = normalize(&root.join(gitdir));
        match main_checkout(&gitdir) {
            Some(main) if main.starts_with(root) && !gitdir.exists() => return None,
            Some(main) => main,
            None if gitdir.exists() => root.to_path_buf(),
            None => return None,
        }
    };
    Some(Match {
        root: root.to_path_buf(),
        target,
        learn: true,
    })
}

fn main_checkout(gitdir: &Path) -> Option<PathBuf> {
    let recorded = fs::read_to_string(gitdir.join("commondir"))
        .map(|common| normalize(&gitdir.join(common.trim())))
        .ok()
        .filter(|common| common.ends_with(".git"));
    let common = match recorded {
        Some(common) => common,
        None => {
            let worktrees = gitdir.parent().filter(|p| p.ends_with(".git/worktrees"))?;
            worktrees.parent()?.to_path_buf()
        }
    };
    Some(common.parent()?.to_path_buf())
}

/// `<repo>/.claude/worktrees/<name>` maps to `<repo>`. The last such segment is
/// used; anything above it is resolved again by the caller.
fn claude_layout(path: &Path) -> Option<Match> {
    let comps: Vec<Component> = path.components().collect();
    let at = layout_at(&comps, &[".claude"], 1)?;
    Some(Match {
        root: canonical_lossy(&comps[..at + 3].iter().collect::<PathBuf>()),
        target: comps[..at].iter().collect(),
        learn: false,
    })
}

fn tool_layout(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let comps: Vec<Component> = path.components().collect();
    let at = layout_at(&comps, &[".herdr", ".t3"], 2)?;
    Some((
        comps[..at + 4].iter().collect(),
        comps[at + 2..at + 3].iter().collect(),
    ))
}

fn layout_at(comps: &[Component], tools: &[&str], below: usize) -> Option<usize> {
    (0..comps.len().saturating_sub(1 + below)).rev().find(|&i| {
        comps[i + 1].as_os_str() == "worktrees" && tools.iter().any(|t| comps[i].as_os_str() == *t)
    })
}

/// Worktree roots that git still lists for the main checkout at `main`.
fn linked_worktrees(main: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(main.join(".git").join("worktrees"))
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let admin = canonicalize(&entry.ok()?.path())?;
            let text = fs::read_to_string(admin.join("gitdir")).ok()?;
            let dotgit = normalize(&admin.join(text.trim()));
            (dotgit.file_name()? == ".git").then(|| dotgit.parent().map(canonical_lossy))?
        })
}

fn as_typed<'a>(typed: &'a Path, real: &Path) -> Option<&'a Path> {
    typed.ancestors().find(|dir| canonical_lossy(dir) == real)
}

fn canonicalize(path: &Path) -> Option<PathBuf> {
    let real = fs::canonicalize(path).ok()?;
    if cfg!(windows)
        && let Some(plain) = real.to_str().and_then(strip_verbatim)
    {
        return Some(plain.into());
    }
    Some(real)
}

fn strip_verbatim(path: &str) -> Option<String> {
    let rest = path.strip_prefix(r"\\?\")?;
    match rest.strip_prefix(r"UNC\") {
        Some(share) => Some(format!(r"\\{share}")),
        None => (rest.as_bytes().get(1) == Some(&b':')).then(|| rest.to_owned()),
    }
}

/// `path` with symlinks resolved as far as it still exists.
fn canonical_lossy(path: &Path) -> PathBuf {
    for base in path.ancestors() {
        if let Some(real) = canonicalize(base) {
            return match path.strip_prefix(base) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            };
        }
    }
    path.to_path_buf()
}

/// Resolves `.` and `..` without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fs {
        _tmp: tempfile::TempDir,
        dir: PathBuf,
    }

    impl Fs {
        fn new() -> Fs {
            let tmp = tempfile::tempdir().unwrap();
            let dir = if cfg!(unix) {
                fs::canonicalize(tmp.path()).unwrap()
            } else {
                tmp.path().to_path_buf()
            };
            Fs { _tmp: tmp, dir }
        }

        fn path(&self, rel: &str) -> String {
            s(&self.dir.join(rel))
        }

        fn mkdir(&self, rel: &str) -> String {
            fs::create_dir_all(self.dir.join(rel)).unwrap();
            self.path(rel)
        }

        fn write(&self, rel: &str, text: &str) {
            let file = self.dir.join(rel);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }

        fn remove(&self, rel: &str) {
            fs::remove_dir_all(self.dir.join(rel)).unwrap();
        }

        fn repo(&self, rel: &str) -> String {
            self.write(&format!("{rel}/.git/HEAD"), "ref: refs/heads/main\n");
            self.path(rel)
        }

        /// Laid out the way `git worktree add` writes it.
        fn worktree(&self, main: &str, rel: &str) -> String {
            let name = Path::new(rel).file_name().unwrap().to_str().unwrap();
            let admin = format!("{main}/.git/worktrees/{name}");
            self.write(&format!("{admin}/commondir"), "../..\n");
            self.write(
                &format!("{admin}/gitdir"),
                &format!("{}\n", self.path(&format!("{rel}/.git"))),
            );
            self.write(
                &format!("{rel}/.git"),
                &format!("gitdir: {}\n", self.path(&admin)),
            );
            self.path(rel)
        }

        #[cfg(unix)]
        fn link(&self, target: &str, rel: &str) -> String {
            std::os::unix::fs::symlink(self.dir.join(target), self.dir.join(rel)).unwrap();
            self.path(rel)
        }
    }

    fn s(p: &Path) -> String {
        p.to_str().unwrap().to_owned()
    }

    fn resolver(recorded: &[(&str, &str)], projects: &[&str]) -> Resolver {
        Resolver::new(
            recorded.iter().map(|(p, m)| ((*p).into(), (*m).into())),
            projects.iter().map(|p| (*p).into()),
            None,
        )
    }

    fn resolve(recorded: &[(&str, &str)], projects: &[&str], path: &str) -> Option<String> {
        resolver(recorded, projects).repo_root(path)
    }

    #[test]
    fn existing_worktree_maps_to_main_checkout_and_is_learned() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        let wt = fs.worktree("repo", "wt/feature");
        let src = fs.mkdir("wt/feature/src");
        let mut r = resolver(&[], &[]);
        assert_eq!(r.repo_root(&wt), Some(main.clone()));
        assert_eq!(r.repo_root(&src), Some(main.clone()));
        assert_eq!(r.learned.get(&wt), Some(&main));
        assert_eq!(r.learned.get(&main), Some(&main));

        let mut again = Resolver::new(r.learned, [], None);
        again.repo_root(&src);
        assert!(again.learned.is_empty());
    }

    #[test]
    fn main_checkout_and_plain_dirs_are_unchanged() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        assert_eq!(resolve(&[], &[], &main), None);
        assert_eq!(resolve(&[], &[], &s(&fs.dir)), None);
        assert_eq!(resolve(&[], &[], "src"), None);
    }

    #[test]
    fn subdirectory_maps_to_the_repo_root() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        let sub = fs.mkdir("repo/crates/x");
        assert_eq!(resolve(&[], &[], &sub), Some(main.clone()));
        assert_eq!(resolve(&[], &[], &fs.path("repo/gone/x")), Some(main));
    }

    #[test]
    fn invalid_git_dir_ends_the_walk() {
        let fs = Fs::new();
        fs.repo("repo");
        fs.mkdir("repo/bad/.git");
        let sub = fs.mkdir("repo/bad/src");
        assert_eq!(resolve(&[], &[], &sub), None);
    }

    #[test]
    fn recorded_repo_resolves_after_it_is_gone() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        let sub = fs.mkdir("repo/src");
        let mut r = resolver(&[], &[]);
        r.repo_root(&sub);
        fs.remove("repo");
        assert_eq!(resolve(&[], &[], &sub), None);
        let mut r = Resolver::new(r.learned, [], None);
        assert_eq!(r.repo_root(&sub), Some(main.clone()));
        assert_eq!(r.repo_root(&main), None);
    }

    #[test]
    fn submodule_is_its_own_root() {
        let fs = Fs::new();
        fs.repo("repo");
        fs.mkdir("repo/.git/modules/sub");
        fs.write("repo/sub/.git", "gitdir: ../.git/modules/sub\n");
        let sub = fs.path("repo/sub");
        assert_eq!(resolve(&[], &[], &sub), None);
        assert_eq!(resolve(&[], &[], &fs.mkdir("repo/sub/src")), Some(sub));
    }

    #[test]
    fn worktree_of_a_bare_repo_is_its_own_root() {
        let fs = Fs::new();
        fs.write("app.git/worktrees/w1/commondir", "../..\n");
        fs.write("w1/.git", "gitdir: ../app.git/worktrees/w1\n");
        let src = fs.mkdir("w1/src");
        assert_eq!(resolve(&[], &[], &src), Some(fs.path("w1")));
    }

    #[test]
    fn git_file_is_enough_when_the_main_checkout_is_hidden() {
        let fs = Fs::new();
        fs.repo("repo");
        let wt = fs.worktree("repo", "wt/w1");
        fs.remove("repo");
        assert_eq!(resolve(&[], &[], &wt), Some(fs.path("repo")));
    }

    #[test]
    fn relative_gitdirs_are_resolved() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        let wt = fs.worktree("repo", "wt/w1");
        fs.write("wt/w1/.git", "gitdir: ../../repo/.git/worktrees/w1\n");
        fs.write("repo/.git/worktrees/w1/gitdir", "../../../../wt/w1/.git\n");
        assert_eq!(resolve(&[], &[], &wt), Some(main.clone()));
        fs.remove("wt");
        assert_eq!(resolve(&[], &[&main], &wt), Some(main));
    }

    #[cfg(unix)]
    #[test]
    fn relative_gitdir_is_resolved_from_the_canonical_worktree_root() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        fs.worktree("repo", "wt/w1");
        fs.write("wt/w1/.git", "gitdir: ../../repo/.git/worktrees/w1\n");
        fs.mkdir("a/b/c");
        let link = fs.link("wt/w1", "a/b/c/link");
        assert_eq!(resolve(&[], &[], &link), Some(main));
    }

    #[test]
    fn deleted_paths_in_a_live_nested_repo_map_to_the_nested_repo() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        let nested = fs.repo("repo/nested");
        let recorded = [(main.as_str(), main.as_str())];
        for gone in ["gone/src", ".claude/worktrees/w1/src"] {
            let path = format!("{nested}/{gone}");
            assert_eq!(resolve(&recorded, &[], &path), Some(nested.clone()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn deleted_paths_in_a_nested_repo_resolve_through_a_recorded_spelling() {
        let fs = Fs::new();
        let main = fs.repo("deep/er/repo");
        let nested = fs.repo("deep/er/repo/nested");
        let link = fs.link("deep/er/repo", "link");
        let recorded = [
            (main.as_str(), main.as_str()),
            (link.as_str(), main.as_str()),
        ];
        for gone in ["gone/src", ".claude/worktrees/w1/src"] {
            let path = format!("{link}/nested/{gone}");
            assert_eq!(
                resolve(&recorded, &[&main, &nested], &path),
                Some(nested.clone())
            );
        }
    }

    #[test]
    fn folders_of_a_recorded_root_without_git_stay_separate() {
        let fs = Fs::new();
        let main = fs.mkdir("repo");
        let sub = fs.mkdir("repo/src");
        let recorded = [(main.as_str(), main.as_str())];
        assert_eq!(resolve(&recorded, &[], &sub), None);
        assert_eq!(resolve(&recorded, &[], &fs.path("repo/gone")), None);
    }

    #[cfg(unix)]
    #[test]
    fn folders_under_a_recorded_spelling_without_git_stay_separate() {
        let fs = Fs::new();
        let main = fs.mkdir("repo");
        fs.mkdir("repo/src");
        let link = fs.link("repo", "link");
        let recorded = [
            (main.as_str(), main.as_str()),
            (link.as_str(), main.as_str()),
        ];
        assert_eq!(resolve(&recorded, &[], &format!("{link}/src")), None);
    }

    #[test]
    fn home_is_never_a_root() {
        let fs = Fs::new();
        let home = fs.repo("home");
        let config = fs.mkdir("home/.config/app");
        let wt = fs.worktree("home", "wt/dotfiles");
        let app = fs.repo("home/p/App");
        let src = fs.mkdir("home/p/App/src");
        let gone = format!("{home}/.claude/worktrees/w1");
        let recorded = [(home.clone(), home.clone()), (wt.clone(), home.clone())];
        let mut r = Resolver::new(recorded, [home.clone()], Some(home.into()));
        for path in [&config, &wt, &gone] {
            assert_eq!(r.repo_root(path), None);
        }
        assert_eq!(r.repo_root(&src), Some(app));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_home_is_never_a_root() {
        let fs = Fs::new();
        let real = fs.repo("var/home");
        fs.mkdir("var/home/notes");
        let link = fs.link("var/home", "home");
        for home in [&real, &link] {
            let mut r = Resolver::new([], [], Some(home.into()));
            assert_eq!(r.repo_root(&format!("{link}/notes")), None);
            assert_eq!(r.repo_root(&format!("{real}/notes")), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn spelling_prefers_canonical_then_smallest_stored_then_typed() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        fs.mkdir("repo/src");
        let a = fs.link("repo", "a");
        let b = fs.link("repo", "b");
        let src = format!("{b}/src");
        assert_eq!(resolve(&[], &[&a, &main], &src), Some(main));
        assert_eq!(resolve(&[], &[&b, &a], &src), Some(a));
        assert_eq!(resolve(&[], &[], &src), Some(b));
    }

    #[cfg(unix)]
    #[test]
    fn main_checkout_keeps_the_stored_symlinked_spelling() {
        let fs = Fs::new();
        fs.repo("repo");
        let wt = fs.worktree("repo", "wt/w1");
        let link = fs.link("repo", "link");
        assert_eq!(resolve(&[], &[&link], &wt), Some(link));
    }

    #[test]
    fn deleted_claude_worktree_maps_by_layout() {
        for path in [
            "/nonexistent/p/App/.claude/worktrees/issue-1",
            "/nonexistent/p/App/.claude/worktrees/issue-1/crates/x",
        ] {
            assert_eq!(resolve(&[], &[], path), Some("/nonexistent/p/App".into()));
        }
    }

    #[test]
    fn deleted_nested_worktree_resolves_to_the_main_checkout() {
        assert_eq!(
            resolve(
                &[("/nonexistent/.herdr/worktrees/App/w1", "/nonexistent/p/App")],
                &[],
                "/nonexistent/.herdr/worktrees/App/w1/.claude/worktrees/foo/src"
            ),
            Some("/nonexistent/p/App".into())
        );
    }

    #[test]
    fn deleted_worktree_maps_by_git_admin_dir_and_is_learned() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        let wt = fs.worktree("repo", "wt/w1");
        fs.remove("wt");
        let mut r = resolver(&[], &[&main]);
        assert_eq!(r.repo_root(&format!("{wt}/src")), Some(main.clone()));
        assert_eq!(r.learned.get(&wt), Some(&main));
    }

    #[test]
    fn leftover_worktree_folder_still_maps_to_the_main_checkout() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        let wt = fs.mkdir("wt/w1");
        let src = fs.mkdir("wt/w1/src");
        let recorded = [(wt.as_str(), main.as_str())];
        assert_eq!(resolve(&recorded, &[], &src), Some(main));
    }

    #[test]
    fn deepest_match_wins_over_a_live_repo_around_it() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        let outer = fs.repo("outer");
        let wt = fs.path("outer/wt/w1");
        let recorded = [(wt.as_str(), main.as_str())];
        assert_eq!(
            resolve(&recorded, &[&outer], &format!("{wt}/src")),
            Some(main.clone())
        );
        assert_eq!(resolve(&recorded, &[], &fs.path("outer/wt")), Some(outer));
    }

    #[test]
    fn recorded_repo_wins_over_a_stale_worktree_entry() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        let reused = fs.worktree("repo", "wt/w1");
        fs.remove("wt");
        let recorded = [(reused.as_str(), reused.as_str())];
        assert_eq!(resolve(&recorded, &[&main], &reused), None);
        assert_eq!(resolve(&[], &[&main], &reused), Some(main));
    }

    #[test]
    fn worktree_listed_by_two_repos_is_not_matched() {
        let fs = Fs::new();
        let main = fs.repo("repo");
        let copy = fs.repo("copy");
        let wt = fs.worktree("repo", "wt/w1");
        fs.worktree("copy", "wt/w1");
        fs.remove("wt");
        assert_eq!(resolve(&[], &[&main, &main], &wt), Some(main.clone()));
        assert_eq!(resolve(&[], &[&main, &copy], &wt), None);
    }

    #[cfg(unix)]
    #[test]
    fn windows_gitdir_is_not_read_as_a_relative_path() {
        let fs = Fs::new();
        fs.write("wt/w1/.git", "gitdir: C:/code/App/.git/worktrees/w1\n");
        assert_eq!(resolve(&[], &[], &fs.path("wt/w1")), None);
    }

    #[test]
    fn verbatim_prefix_is_stripped() {
        assert_eq!(strip_verbatim(r"\\?\C:\repo").as_deref(), Some(r"C:\repo"));
        assert_eq!(
            strip_verbatim(r"\\?\UNC\srv\x").as_deref(),
            Some(r"\\srv\x")
        );
        assert_eq!(strip_verbatim(r"\\?\Volume{1}\x"), None);
        assert_eq!(strip_verbatim(r"C:\repo"), None);
    }

    fn by_name(roots: &[&str], path: &str) -> Option<String> {
        let mut r = resolver(&[], roots);
        r.match_names(roots.iter().map(|p| (*p).to_owned()));
        r.repo_root(path)
    }

    #[test]
    fn deleted_tool_worktree_maps_to_the_only_repo_of_that_name() {
        let fs = Fs::new();
        let app = fs.repo("p/App");
        for tool in [".herdr", ".t3"] {
            let wt = fs.path(&format!("{tool}/worktrees/App/w1"));
            let src = format!("{wt}/src");
            let mut r = resolver(&[], &[&app]);
            assert_eq!(r.repo_root(&src), None);
            r.match_names([app.clone()]);
            assert_eq!(r.repo_root(&src), Some(app.clone()));
            assert_eq!(r.learned.get(&wt), Some(&app));
        }
        let other = fs.path("worktrees/App/w1");
        assert_eq!(by_name(&[&app], &other), None);
        let existing = fs.mkdir(".herdr/worktrees/App/w2");
        assert_eq!(by_name(&[&app], &existing), None);
        assert_eq!(by_name(&[&app], &format!("{existing}/gone")), None);
    }

    #[test]
    fn name_matching_needs_exactly_one_visible_repo() {
        let fs = Fs::new();
        let app = fs.repo("p/App");
        let second = fs.repo("q/App");
        let hidden = fs.path("hidden/App");
        let no_git = fs.mkdir("plain/App");
        let wt = fs.path(".herdr/worktrees/App/w1");
        let in_worktree = fs.path(".herdr/worktrees/App/w2/sub/App");
        assert_eq!(by_name(&[], &wt), None);
        assert_eq!(by_name(&[&fs.path("p/Other")], &wt), None);
        assert_eq!(by_name(&[&app, &second], &wt), None);
        assert_eq!(by_name(&[&app, &hidden], &wt), None);
        assert_eq!(by_name(&[&hidden], &wt), None);
        assert_eq!(by_name(&[&no_git], &wt), None);
        assert_eq!(by_name(&[&app, &in_worktree], &wt), Some(app));
    }
}
