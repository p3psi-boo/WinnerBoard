use std::{cmp::Reverse, collections::BTreeSet};

use super::{APPS_PER_PAGE, Action, AppPage, State, shell_app};

impl State {
    pub(super) fn restore_app_order(&mut self) {
        let mut moved = Vec::new();
        for (index, id) in &self.library.order {
            if let Some(position) = self.catalog.iter().position(|app| app.id == *id) {
                moved.push((*index, self.catalog.remove(position)));
            }
        }
        moved.sort_by_key(|(index, _)| *index);
        for (index, app) in moved {
            self.catalog.insert(index.min(self.catalog.len()), app);
        }
        self.library.folders.retain_mut(|(_, ids)| {
            ids.retain(|id| self.catalog.iter().any(|app| &app.id == id));
            ids.len() > 1
        });
    }

    pub(super) fn browse_apps(&mut self, query: String, index: usize) {
        let lower = query.trim().to_lowercase();
        let terms: Vec<_> = lower.split_whitespace().collect();
        let grouped: BTreeSet<_> = self
            .library
            .folders
            .iter()
            .flat_map(|(_, ids)| ids.iter().skip(1))
            .collect();
        let mut matches: Vec<_> = self
            .catalog
            .iter()
            .filter(|app| {
                if terms.is_empty() {
                    !grouped.contains(&app.id)
                } else {
                    terms.iter().all(|term| app.keywords.contains(term))
                }
            })
            .collect();
        let settings = &self.desktop.settings;
        if !terms.is_empty() {
            matches.sort_by_cached_key(|app| {
                let name = app.name.to_lowercase();
                let rank = if name == lower {
                    0
                } else if name.starts_with(&lower) {
                    1
                } else if name.contains(&lower) {
                    2
                } else {
                    3
                };
                (
                    rank,
                    Reverse(self.launch_counts.get(&app.id).copied().unwrap_or(0)),
                    settings
                        .recent
                        .iter()
                        .position(|id| id == &app.id)
                        .unwrap_or(usize::MAX),
                )
            });
        }
        let pages = matches.len().div_ceil(APPS_PER_PAGE).max(1);
        let index = index.min(pages - 1);
        let mut shown: Vec<_> = matches
            .into_iter()
            .skip(index * APPS_PER_PAGE)
            .take(APPS_PER_PAGE)
            .collect();
        let count = shown.len();
        let mut extra = Vec::new();
        if terms.is_empty() {
            for (_, ids) in &self.library.folders {
                if shown.iter().any(|app| app.id == ids[0]) {
                    extra.extend(ids.iter().skip(1).map(String::as_str));
                }
            }
        }
        for id in extra
            .into_iter()
            .chain(std::iter::once("winnerboard-ink"))
            .chain(
                settings
                    .pinned
                    .iter()
                    .chain(&settings.recent)
                    .chain(&self.desktop.frequent)
                    .map(String::as_str),
            )
        {
            if !shown.iter().any(|app| app.id == id)
                && let Some(app) = self.catalog.iter().find(|app| app.id == id)
            {
                shown.push(app);
            }
        }
        self.desktop.app_page = Some(AppPage {
            query,
            index,
            pages,
            count,
        });
        self.desktop.apps = shown.into_iter().map(shell_app).collect();
        self.wm.changed = true;
    }

    pub(super) fn arrange_apps(&mut self, action: Action) {
        let folders = &mut self.library.folders;
        match action {
            Action::ArrangeApp { id, target, group } if id != target => {
                let Some(from) = self.catalog.iter().position(|app| app.id == id) else {
                    return;
                };
                let Some(to) = self.catalog.iter().position(|app| app.id == target) else {
                    return;
                };
                if group {
                    if folders.iter().any(|(_, ids)| ids.contains(&id)) {
                        return;
                    }
                    let total: usize = folders.iter().map(|(_, ids)| ids.len()).sum();
                    let folder = folders.iter_mut().find(|(_, ids)| ids.contains(&target));
                    if total + 1 + usize::from(folder.is_none()) > 32
                        || folder.as_ref().is_some_and(|(_, ids)| ids.len() >= 16)
                    {
                        self.desktop.message = Some("Folder limit reached".into());
                        self.wm.changed = true;
                        return;
                    }
                    if let Some((_, ids)) = folder {
                        ids.push(id);
                    } else {
                        folders.push(("Folder".into(), vec![target, id]));
                    }
                } else {
                    let order = &mut self.library.order;
                    if !order.iter().any(|(_, old)| *old == id) {
                        if order.len() >= 128 {
                            self.desktop.message = Some("App order limit reached".into());
                            self.wm.changed = true;
                            return;
                        }
                        order.push((to, id));
                    }
                    let app = self.catalog.remove(from);
                    self.catalog.insert(to, app);
                    for (index, old) in order {
                        if let Some(position) = self.catalog.iter().position(|app| app.id == *old) {
                            *index = position;
                        }
                    }
                }
            }
            Action::RenameFolder { id, name } => {
                let name = name.trim();
                if name.is_empty()
                    || name.chars().count() > 32
                    || name.chars().any(char::is_control)
                {
                    return;
                }
                let Some((title, _)) = folders.iter_mut().find(|(_, ids)| ids.contains(&id)) else {
                    return;
                };
                *title = name.into();
            }
            Action::RemoveFromFolder(id) => {
                let Some((_, ids)) = folders.iter_mut().find(|(_, ids)| ids.contains(&id)) else {
                    return;
                };
                ids.retain(|old| *old != id);
                folders.retain(|(_, ids)| ids.len() > 1);
            }
            _ => return,
        }
        if let Some(page) = &self.desktop.app_page {
            self.browse_apps(page.query.clone(), page.index);
        } else {
            self.desktop.apps.clone_from(&self.catalog);
        }
        if let Some(writer) = &self.writer {
            writer.submit_data(&self.desktop.settings, &self.library);
        }
        self.wm.changed = true;
    }
}
