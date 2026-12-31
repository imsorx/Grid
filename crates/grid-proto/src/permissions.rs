use bitflags::bitflags;
use serde::{Deserialize, Serialize};

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct Permission: u64 {
        const MANAGE_WORKSPACE        = 1 << 0;
        const MANAGE_ROLES            = 1 << 1;
        const MANAGE_CHANNELS         = 1 << 2;
        const MANAGE_INVITES          = 1 << 3;
        const APPROVE_MEMBERS         = 1 << 4;
        const VIEW_AUDIT_LOG          = 1 << 5;
        const KICK_MEMBERS            = 1 << 6;
        const BAN_MEMBERS             = 1 << 7;
        const TIMEOUT_MEMBERS         = 1 << 8;
        const VIEW_CHANNEL            = 1 << 9;
        const SEND_MESSAGES           = 1 << 10;
        const SEND_IN_THREADS         = 1 << 11;
        const MANAGE_MESSAGES         = 1 << 12;
        const ATTACH_FILES            = 1 << 13;
        const ADD_REACTIONS           = 1 << 14;
        const MENTION_EVERYONE        = 1 << 15;
        const CREATE_PUBLIC_CHANNELS  = 1 << 16;
        const CREATE_PRIVATE_CHANNELS = 1 << 17;
        const SEARCH_MESSAGES         = 1 << 18;
        const CONNECT_VOICE           = 1 << 19;
    }
}

impl Default for Permission {
    fn default() -> Self {
        Self::empty()
    }
}

impl Permission {
    pub fn admin_defaults() -> Self {
        Self::all()
    }

    pub fn moderator_defaults() -> Self {
        Self::member_defaults()
            | Self::MANAGE_MESSAGES
            | Self::KICK_MEMBERS
            | Self::TIMEOUT_MEMBERS
            | Self::MANAGE_INVITES
            | Self::VIEW_AUDIT_LOG
            | Self::APPROVE_MEMBERS
    }

    pub fn member_defaults() -> Self {
        Self::VIEW_CHANNEL
            | Self::SEND_MESSAGES
            | Self::SEND_IN_THREADS
            | Self::ATTACH_FILES
            | Self::ADD_REACTIONS
            | Self::SEARCH_MESSAGES
            | Self::CREATE_PUBLIC_CHANNELS
            | Self::CREATE_PRIVATE_CHANNELS
            | Self::CONNECT_VOICE
    }

    pub fn guest_defaults() -> Self {
        Self::VIEW_CHANNEL
            | Self::SEND_MESSAGES
            | Self::SEND_IN_THREADS
            | Self::ATTACH_FILES
            | Self::ADD_REACTIONS
            | Self::SEARCH_MESSAGES
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PermissionOverride {
    pub allow: Permission,
    pub deny: Permission,
}

pub fn resolve_permissions(
    is_admin: bool,
    base_roles: &[Permission],
    role_overrides: &[PermissionOverride],
    member_override: Option<PermissionOverride>,
) -> Permission {
    if is_admin {
        return Permission::all();
    }

    let mut perms = base_roles
        .iter()
        .copied()
        .fold(Permission::empty(), |acc, p| acc | p);

    let mut role_deny = Permission::empty();
    let mut role_allow = Permission::empty();
    for ov in role_overrides {
        role_deny |= ov.deny;
        role_allow |= ov.allow;
    }
    perms = (perms & !role_deny) | role_allow;

    if let Some(m) = member_override {
        perms = (perms & !m.deny) | m.allow;
    }

    perms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_short_circuits_all_overrides() {
        let member_deny = Some(PermissionOverride {
            allow: Permission::empty(),
            deny: Permission::VIEW_CHANNEL | Permission::SEND_MESSAGES,
        });
        let resolved = resolve_permissions(
            true,
            &[Permission::guest_defaults()],
            &[PermissionOverride {
                allow: Permission::empty(),
                deny: Permission::all(),
            }],
            member_deny,
        );
        assert_eq!(resolved, Permission::all());
    }

    #[test]
    fn moderator_has_approve_members_but_not_manage_roles_or_ban() {
        let m = Permission::moderator_defaults();
        assert!(m.contains(Permission::APPROVE_MEMBERS));
        assert!(m.contains(Permission::MANAGE_MESSAGES));
        assert!(m.contains(Permission::KICK_MEMBERS));
        assert!(m.contains(Permission::TIMEOUT_MEMBERS));
        assert!(m.contains(Permission::MANAGE_INVITES));
        assert!(m.contains(Permission::VIEW_AUDIT_LOG));
        assert!(!m.contains(Permission::MANAGE_ROLES));
        assert!(!m.contains(Permission::BAN_MEMBERS));
        assert!(!m.contains(Permission::MANAGE_WORKSPACE));
    }

    #[test]
    fn member_override_wins_over_role_override() {
        let base = [Permission::member_defaults()];
        let role_overrides = [PermissionOverride {
            allow: Permission::ATTACH_FILES,
            deny: Permission::SEND_MESSAGES,
        }];
        let member_override = Some(PermissionOverride {
            allow: Permission::SEND_MESSAGES,
            deny: Permission::ATTACH_FILES,
        });
        let resolved = resolve_permissions(false, &base, &role_overrides, member_override);
        assert!(resolved.contains(Permission::SEND_MESSAGES));
        assert!(!resolved.contains(Permission::ATTACH_FILES));
    }

    #[test]
    fn guest_cannot_create_channels_or_mention_everyone() {
        let g = Permission::guest_defaults();
        assert!(g.contains(Permission::VIEW_CHANNEL));
        assert!(g.contains(Permission::SEND_MESSAGES));
        assert!(!g.contains(Permission::CREATE_PUBLIC_CHANNELS));
        assert!(!g.contains(Permission::CREATE_PRIVATE_CHANNELS));
        assert!(!g.contains(Permission::MENTION_EVERYONE));
    }

    #[test]
    fn role_override_allow_wins_over_role_deny_in_same_layer() {
        let base = [Permission::member_defaults()];
        let role_overrides = [
            PermissionOverride {
                allow: Permission::empty(),
                deny: Permission::SEND_MESSAGES,
            },
            PermissionOverride {
                allow: Permission::SEND_MESSAGES,
                deny: Permission::empty(),
            },
        ];
        let resolved = resolve_permissions(false, &base, &role_overrides, None);
        assert!(resolved.contains(Permission::SEND_MESSAGES));
    }
}
