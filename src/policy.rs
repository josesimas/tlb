//! Who may do what. Written by a person in `tlb/policy.toml`, never by TLB or a model, and
//! applied by fixed code: before a route is compiled, while its plan is checked, and on every
//! call. docs/DESIGN.md, section 9.1.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::contract::Auth;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    #[serde(default)]
    pub defaults: Defaults,
    /// Rules per entity: the table a route is about, named by the first segment of its path.
    #[serde(default)]
    pub entity: BTreeMap<String, Entity>,
    #[serde(default)]
    pub routes: Routes,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    /// What an entity nobody declared is.
    #[serde(default)]
    pub new_entities: NewEntities,
    /// The column that says whose a row is, where an entity doesn't name its own.
    #[serde(default = "owner_id")]
    pub owner_column: String,
}

fn owner_id() -> String {
    "owner_id".into()
}

impl Default for Defaults {
    fn default() -> Self {
        Defaults {
            new_entities: NewEntities::default(),
            owner_column: owner_id(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NewEntities {
    /// Private to each caller: rows belong to whoever wrote them.
    #[default]
    Owned,
    /// Anyone signed in reads every row; rows are changed only by their owner.
    SharedRead,
    /// Nothing is compiled for an entity the policy doesn't name.
    Deny,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entity {
    /// The column that says whose a row is. With it, a caller changes only their own rows, and
    /// reads only their own unless `read` says more.
    #[serde(default)]
    pub owner: Option<String>,
    /// Columns no contract may read or write.
    #[serde(default)]
    pub private: Vec<String>,
    /// Who may read: `owner` (the default with an owner column), `user` (anyone signed in),
    /// `public`, `role:<name>` or `deny`.
    #[serde(default)]
    pub read: Option<Access>,
    /// Who may change rows: `owner`, `user`, `role:<name>` or `deny`.
    #[serde(default)]
    pub write: Option<Access>,
    /// Who may add rows, if not the same as `write`.
    #[serde(default)]
    pub create: Option<Access>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum Access {
    Public,
    User,
    Owner,
    Role(String),
    Deny,
}

impl TryFrom<String> for Access {
    type Error = String;

    fn try_from(s: String) -> Result<Access, String> {
        Ok(match s.as_str() {
            "public" => Access::Public,
            "user" => Access::User,
            "owner" => Access::Owner,
            "deny" => Access::Deny,
            other => match other.strip_prefix("role:") {
                Some(role) if !role.is_empty() => Access::Role(role.to_string()),
                _ => return Err(format!("{s:?} isn't public, user, owner, role:<name> or deny")),
            },
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Routes {
    /// Paths nothing is served or compiled for. `*` stands for one segment and `**` for any
    /// number; inside a segment `*` stands for any text.
    #[serde(default)]
    pub deny: Vec<String>,
}

/// What the policy says about one kind of call on one entity.
#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    /// Who may call.
    pub auth: Auth,
    /// The column the call must filter on or stamp with the caller, if rows are theirs alone
    /// for this kind of call.
    pub scoped_by: Option<String>,
}

/// What a call does to its entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Read,
    Create,
    Write,
}

impl Kind {
    /// A `GET` reads, a `POST` to a collection adds, everything else changes.
    pub fn of(method: &str, path_has_id: bool) -> Kind {
        match method {
            "GET" | "HEAD" => Kind::Read,
            "POST" if !path_has_id => Kind::Create,
            _ => Kind::Write,
        }
    }
}

impl Policy {
    /// The policy in `file`. No file is the default policy: every entity private to its caller.
    pub fn load(file: &Path) -> Result<Policy> {
        if !file.exists() {
            return Ok(Policy::default());
        }
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("can't read {}", file.display()))?;
        let policy: Policy =
            toml::from_str(&text).with_context(|| format!("{} isn't a policy", file.display()))?;
        policy
            .check()
            .with_context(|| format!("in {}", file.display()))?;
        Ok(policy)
    }

    fn check(&self) -> Result<()> {
        for (name, e) in &self.entity {
            let owned = e.owner.is_some();
            for (what, access) in [("read", &e.read), ("write", &e.write), ("create", &e.create)] {
                match access {
                    Some(Access::Owner) if !owned => {
                        bail!("entity.{name}.{what} is \"owner\", but the entity has no owner column")
                    }
                    Some(Access::Public) if what != "read" => {
                        bail!("entity.{name}.{what} can't be public: a change needs a caller")
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Whether the path is one nothing is served or compiled for.
    pub fn route_denied(&self, path: &str) -> bool {
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        self.routes.deny.iter().any(|pattern| {
            let pattern: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
            glob(&pattern, &segments)
        })
    }

    /// The entity as declared, or as the defaults make an undeclared one. None: the policy
    /// doesn't allow entities it doesn't name.
    pub fn entity(&self, name: &str) -> Option<Entity> {
        if let Some(e) = self.entity.get(name) {
            return Some(e.clone());
        }
        let owner = Some(self.defaults.owner_column.clone());
        match self.defaults.new_entities {
            NewEntities::Owned => Some(Entity {
                owner,
                ..Entity::default()
            }),
            NewEntities::SharedRead => Some(Entity {
                owner,
                read: Some(Access::User),
                ..Entity::default()
            }),
            NewEntities::Deny => None,
        }
    }

    /// Whether the policy names the entity itself.
    pub fn declares(&self, name: &str) -> bool {
        self.entity.contains_key(name)
    }

    /// Who may make this kind of call on the entity, and whether rows are the caller's alone.
    /// None: nobody may.
    pub fn rule(&self, entity: &str, kind: Kind) -> Option<Rule> {
        let e = self.entity(entity)?;
        let by_default = if e.owner.is_some() {
            Access::Owner
        } else {
            Access::User
        };
        let access = match kind {
            Kind::Read => e.read.clone(),
            Kind::Write => e.write.clone(),
            Kind::Create => e.create.clone().or(e.write.clone()),
        }
        .unwrap_or(by_default);
        // A change to an entity with an owner is always scoped to the caller, whoever else may
        // make one; a read only when reading is the owner's alone.
        let scoped = |always: bool| if always { e.owner.clone() } else { None };
        Some(match access {
            Access::Deny => return None,
            Access::Public => Rule {
                auth: Auth::Public,
                scoped_by: None,
            },
            Access::Owner => Rule {
                auth: Auth::User,
                scoped_by: e.owner.clone(),
            },
            Access::User => Rule {
                auth: Auth::User,
                scoped_by: scoped(kind != Kind::Read),
            },
            // A role stands above ownership: an admin changes anyone's rows.
            Access::Role(role) => Rule {
                auth: Auth::Role(role),
                scoped_by: None,
            },
        })
    }

    /// Whether no contract may touch this column.
    pub fn is_private(&self, table: &str, column: &str) -> bool {
        self.entity
            .get(table)
            .is_some_and(|e| e.private.iter().any(|c| c.eq_ignore_ascii_case(column)))
    }

    /// The owner column of a table, if its rows belong to callers.
    pub fn owner_of(&self, table: &str) -> Option<String> {
        self.entity(table).and_then(|e| e.owner)
    }
}

/// Whether the segments fit the pattern.
fn glob(pattern: &[&str], segments: &[&str]) -> bool {
    match pattern.split_first() {
        None => segments.is_empty(),
        Some((&"**", rest)) => (0..=segments.len()).any(|skip| glob(rest, &segments[skip..])),
        Some((first, rest)) => match segments.split_first() {
            Some((segment, others)) => wildcard(first, segment) && glob(rest, others),
            None => false,
        },
    }
}

/// Whether the text fits a pattern in which `*` stands for any text.
fn wildcard(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((before, after)) => {
            text.len() >= before.len()
                && text.starts_with(before)
                && (0..=text.len() - before.len())
                    .filter(|i| text.is_char_boundary(before.len() + i))
                    .any(|i| wildcard(after, &text[before.len() + i..]))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(text: &str) -> Policy {
        let p: Policy = toml::from_str(text).unwrap();
        p.check().unwrap();
        p
    }

    const SHOP: &str = r#"
[entity.todos]
owner = "owner_id"

[entity.users]
owner = "id"
private = ["password_hash"]
create = "deny"

[entity.products]
read = "public"
write = "role:admin"

[entity.posts]
owner = "author_id"
read = "user"

[entity.audit]
read = "deny"
write = "deny"

[routes]
deny = ["/admin/**", "/**/make-*-admin", "/internal/*"]
"#;

    #[test]
    fn rules_follow_the_entity() {
        let p = policy(SHOP);
        let user = |column: Option<&str>| Rule {
            auth: Auth::User,
            scoped_by: column.map(String::from),
        };
        for kind in [Kind::Read, Kind::Create, Kind::Write] {
            assert_eq!(p.rule("todos", kind), Some(user(Some("owner_id"))), "{kind:?}");
        }
        assert_eq!(p.rule("users", Kind::Read), Some(user(Some("id"))));
        assert_eq!(p.rule("users", Kind::Create), None);
        assert_eq!(
            p.rule("products", Kind::Read),
            Some(Rule { auth: Auth::Public, scoped_by: None })
        );
        assert_eq!(
            p.rule("products", Kind::Create),
            Some(Rule { auth: Auth::Role("admin".into()), scoped_by: None })
        );
        // Everyone signed in reads posts; only the author changes one.
        assert_eq!(p.rule("posts", Kind::Read), Some(user(None)));
        assert_eq!(p.rule("posts", Kind::Write), Some(user(Some("author_id"))));
        assert_eq!(p.rule("audit", Kind::Read), None);
        assert_eq!(p.rule("audit", Kind::Write), None);
        assert!(p.is_private("users", "Password_Hash"));
        assert!(!p.is_private("users", "name"));
        assert!(!p.is_private("todos", "title"));
    }

    #[test]
    fn an_undeclared_entity_is_what_the_defaults_say() {
        let owned = Policy::default();
        assert_eq!(
            owned.rule("notes", Kind::Read).unwrap().scoped_by.as_deref(),
            Some("owner_id")
        );
        assert_eq!(owned.owner_of("notes").as_deref(), Some("owner_id"));
        assert!(!owned.declares("notes"));

        let shared = policy("[defaults]\nnew_entities = \"shared-read\"\nowner_column = \"by\"");
        assert_eq!(shared.rule("notes", Kind::Read).unwrap().scoped_by, None);
        assert_eq!(shared.rule("notes", Kind::Write).unwrap().scoped_by.as_deref(), Some("by"));

        let closed = policy("[defaults]\nnew_entities = \"deny\"\n[entity.todos]\nowner = \"o\"");
        assert_eq!(closed.rule("notes", Kind::Read), None);
        assert!(closed.rule("todos", Kind::Read).is_some());
    }

    #[test]
    fn denied_routes_are_matched_by_segment() {
        let p = policy(SHOP);
        for path in ["/admin", "/admin/users/1", "/users/7/make-me-admin", "/make-x-admin", "/internal/jobs"] {
            assert!(p.route_denied(path), "{path}");
        }
        for path in ["/todos", "/administrator", "/users/make-admin", "/internal", "/internal/a/b"] {
            assert!(!p.route_denied(path), "{path}");
        }
        assert!(!Policy::default().route_denied("/admin"));
    }

    #[test]
    fn a_policy_that_contradicts_itself_is_refused() {
        let bad = |text: &str| toml::from_str::<Policy>(text).map_err(|e| e.to_string()).and_then(|p| p.check().map_err(|e| e.to_string()));
        assert!(bad("[entity.a]\nread = \"owner\"").unwrap_err().contains("no owner column"));
        assert!(bad("[entity.a]\nwrite = \"public\"").unwrap_err().contains("can't be public"));
        assert!(bad("[entity.a]\nread = \"everyone\"").is_err());
        assert!(bad("[entity.a]\nreads = \"user\"").is_err());
    }

    #[test]
    fn kinds_follow_the_method() {
        assert_eq!(Kind::of("GET", true), Kind::Read);
        assert_eq!(Kind::of("POST", false), Kind::Create);
        assert_eq!(Kind::of("POST", true), Kind::Write);
        assert_eq!(Kind::of("DELETE", true), Kind::Write);
    }
}
