use org_core::{ApiError, Principal};
use rusqlite::{params, Connection, OptionalExtension};

pub(super) fn can_access(principal: &Principal, member: bool, group: Option<&str>) -> bool {
    if principal.is_external_guest() {
        return member;
    }
    member || principal.is_org_admin() || group.is_some_and(|slug| principal.is_member_of(slug))
}

pub(super) struct RoomAccess {
    pub max_hops: i64,
    pub stopped: bool,
    pub is_guest: bool,
}

pub(super) fn authorize_room(
    conn: &Connection,
    principal: &Principal,
    room_id: &str,
) -> Result<RoomAccess, ApiError> {
    let mut stmt = conn.prepare_cached(
        "SELECT r.max_hops, r.stopped, r.group_slug, m.is_guest
         FROM rooms r LEFT JOIN room_members m ON m.room_id = r.id AND m.user_id = ?2
         WHERE r.id = ?1",
    )?;
    let (max_hops, stopped, group, guest) = stmt
        .query_row(params![room_id, principal.user_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<bool>>(3)?,
            ))
        })
        .optional()?
        .ok_or_else(|| ApiError::not_found("room_not_found", "room not found"))?;
    if !can_access(principal, guest.is_some(), group.as_deref()) {
        return Err(ApiError::forbidden(
            "room_forbidden",
            if principal.is_external_guest() {
                "external guest is not assigned to this room"
            } else {
                "caller does not have access to this room"
            },
        ));
    }
    Ok(RoomAccess {
        max_hops,
        stopped,
        is_guest: principal.is_external_guest() || guest == Some(true),
    })
}
