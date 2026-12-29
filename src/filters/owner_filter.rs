#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_inline_in_public_items)]
use clap::{
    Arg, Command, Error,
    builder::TypedValueParser,
    error::{ContextKind, ContextValue, ErrorKind},
};
use core::{fmt, mem, ptr};
use std::ffi::{CString, OsStr};

/// Errors produced while parsing an owner specification.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::exhaustive_enums)]
pub enum ParseOwnerError {
    /// Neither a user nor a group was given
    Empty,
    /// More than one `:` separator.
    InvalidFormat,
    UnknownUser(String),
    UnknownGroup(String),
}

impl fmt::Display for ParseOwnerError {
    #[allow(clippy::ref_patterns)] //annoying
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Empty => write!(f, "expected a user and/or group"),
            Self::InvalidFormat => write!(f, "expected [user][:group]"),
            Self::UnknownUser(ref name) => write!(f, "unknown user '{name}'"),
            Self::UnknownGroup(ref name) => write!(f, "unknown group '{name}'"),
        }
    }
}

impl core::error::Error for ParseOwnerError {}

/// A resolved id together with whether the match is inverted (`!` prefix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IdMatch {
    id: u32,
    negate: bool,
}

impl IdMatch {
    #[inline]
    const fn matches(self, actual: u32) -> bool {
        (self.id == actual) != self.negate
    }
}

/**
 A filter on the owning user and/or group of an entry.

 The accepted syntax is `[user][:group]`, where either side may be a name or a numeric id,
 and either side may be prefixed with `!` to exclude instead of include.
 Names are resolved once, when parsing, so matching is a plain integer comparison.

 # Examples

 ```
 use fdf::filters::OwnerFilter;

 // Numeric ids need no lookups
 let filter = OwnerFilter::from_string("1000:100").unwrap();
 assert!(filter.matches_ids(1000, 100));
 assert!(!filter.matches_ids(1001, 100));

 // Group only, negated user
 let filter = OwnerFilter::from_string("!0").unwrap();
 assert!(filter.matches_ids(1000, 0));
 assert!(!filter.matches_ids(0, 0));

 assert!(OwnerFilter::from_string(":").is_err());
 ```
*/
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerFilter {
    uid: Option<IdMatch>,
    gid: Option<IdMatch>,
}

impl OwnerFilter {
    /// Parses `[user][:group]`, resolving names via the system user/group databases.
    pub fn from_string(input: &str) -> Result<Self, ParseOwnerError> {
        let mut parts = input.split(':');
        let user = parts.next().unwrap_or("");
        let group = parts.next().unwrap_or("");
        if parts.next().is_some() {
            return Err(ParseOwnerError::InvalidFormat);
        }

        let uid = Self::parse_side(user, lookup_uid, ParseOwnerError::UnknownUser)?;
        let gid = Self::parse_side(group, lookup_gid, ParseOwnerError::UnknownGroup)?;

        if uid.is_none() && gid.is_none() {
            return Err(ParseOwnerError::Empty);
        }
        Ok(Self { uid, gid })
    }

    fn parse_side(
        side: &str,
        lookup: fn(&str) -> Option<u32>,
        unknown: fn(String) -> ParseOwnerError,
    ) -> Result<Option<IdMatch>, ParseOwnerError> {
        let (negate, name) = side
            .strip_prefix('!')
            .map_or((false, side), |rest| (true, rest));
        if name.is_empty() {
            // A bare `!` is meaningless, an empty side just means "don't care".
            return if negate {
                Err(ParseOwnerError::Empty)
            } else {
                Ok(None)
            };
        }
        let id = name
            .parse::<u32>()
            .ok()
            .or_else(|| lookup(name))
            .ok_or_else(|| unknown(name.to_owned()))?;
        Ok(Some(IdMatch { id, negate }))
    }

    /// Returns true if the given owner and group satisfy this filter.
    #[inline]
    #[must_use]
    pub fn matches_ids(&self, uid: u32, gid: u32) -> bool {
        self.uid.is_none_or(|m| m.matches(uid)) && self.gid.is_none_or(|m| m.matches(gid))
    }
}

/// Initial scratch size if `sysconf` gives no hint.
const DEFAULT_LOOKUP_BUF: usize = 1024;
/// Upper bound , stop a misbehaving NSS from growing it forever.
const MAX_LOOKUP_BUF: usize = 1 << 20;

fn lookup_uid(name: &str) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut size = DEFAULT_LOOKUP_BUF;
    loop {
        let mut buf = vec![0u8; size];
        // SAFETY: zeroed `passwd` is a valid out-parameter (plain data), all pointers are valid
        let (rc, found, uid) = unsafe {
            let mut pwd: libc::passwd = mem::zeroed();
            let mut result: *mut libc::passwd = ptr::null_mut();
            let rc = libc::getpwnam_r(
                cname.as_ptr(),
                &raw mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut result,
            );
            (rc, !result.is_null(), pwd.pw_uid)
        };
        match rc {
            0 => return found.then_some(uid),
            libc::ERANGE if size < MAX_LOOKUP_BUF => size *= 2,
            _ => return None,
        }
    }
}

fn lookup_gid(name: &str) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut size = DEFAULT_LOOKUP_BUF;
    loop {
        let mut buf = vec![0u8; size];
        // SAFETY: as in `lookup_uid`, for `group`.
        let (rc, found, gid) = unsafe {
            let mut grp: libc::group = mem::zeroed();
            let mut result: *mut libc::group = ptr::null_mut();
            let rc = libc::getgrnam_r(
                cname.as_ptr(),
                &raw mut grp,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut result,
            );
            (rc, !result.is_null(), grp.gr_gid)
        };
        match rc {
            0 => return found.then_some(gid),
            libc::ERANGE if size < MAX_LOOKUP_BUF => size *= 2,
            _ => return None,
        }
    }
}

/// Clap value parser for [`OwnerFilter`].
#[allow(clippy::exhaustive_structs)]
#[derive(Clone, Copy, Debug)]
pub struct OwnerFilterParser;

impl TypedValueParser for OwnerFilterParser {
    type Value = OwnerFilter;
    fn parse_ref(
        &self,
        cmd: &Command,
        _arg: Option<&Arg>,
        value: &OsStr,
    ) -> Result<Self::Value, Error> {
        let value_str = value
            .to_str()
            .ok_or_else(|| Error::new(ErrorKind::InvalidUtf8).with_cmd(cmd))?;

        OwnerFilter::from_string(value_str).map_err(|err| {
            let mut error = Error::new(ErrorKind::InvalidValue).with_cmd(cmd);
            error.insert(
                ContextKind::InvalidArg,
                ContextValue::String("--owner <USER:GROUP>".into()),
            );
            error.insert(
                ContextKind::InvalidValue,
                ContextValue::String(format!("'{value_str}' ({err})")),
            );
            error.insert(
                ContextKind::SuggestedValue,
                ContextValue::Strings(vec![
                    "alice".into(),
                    ":staff".into(),
                    "alice:staff".into(),
                    "!root".into(),
                    "1000:100".into(),
                ]),
            );
            error
        })
    }
}
