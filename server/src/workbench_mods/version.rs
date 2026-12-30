use std::cmp::Ordering;
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
enum PreRelease {
    Numeric(u64),
    Alpha(String),
}

impl PreRelease {
    fn parse(text: &str) -> Result<Self, String> {
        if text.is_empty()
            || !text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(format!("invalid prerelease identifier {text:?}"));
        }
        if text.bytes().all(|byte| byte.is_ascii_digit()) {
            if text.len() > 1 && text.starts_with('0') {
                return Err(format!("numeric prerelease identifier {text:?} has a leading zero"));
            }
            let number = text
                .parse::<u64>()
                .map_err(|_| format!("numeric prerelease identifier {text:?} is too large"))?;
            Ok(Self::Numeric(number))
        } else {
            Ok(Self::Alpha(text.to_owned()))
        }
    }
}

impl Ord for PreRelease {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(left), Self::Numeric(right)) => left.cmp(right),
            (Self::Numeric(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Alpha(left), Self::Alpha(right)) => left.cmp(right),
        }
    }
}

impl PartialOrd for PreRelease {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<PreRelease>,
    build: String,
}

impl Version {
    pub fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();
        if input.is_empty() {
            return Err("semantic version is empty".to_owned());
        }
        let (without_build, build) = match input.split_once('+') {
            Some((left, right)) => {
                if right.is_empty()
                    || !right
                        .split('.')
                        .all(|part| {
                            !part.is_empty()
                                && part
                                    .bytes()
                                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                        })
                {
                    return Err(format!("invalid semantic version {input:?}"));
                }
                (left, right.to_owned())
            }
            None => (input, String::new()),
        };
        let (core, prerelease) = match without_build.split_once('-') {
            Some((left, right)) => {
                let mut values = Vec::new();
                for part in right.split('.') {
                    values.push(PreRelease::parse(part)?);
                }
                (left, values)
            }
            None => (without_build, Vec::new()),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3 {
            return Err(format!("semantic version {input:?} must have three numeric parts"));
        }
        let parse_number = |part: &str| -> Result<u64, String> {
            if part.is_empty()
                || (part.len() > 1 && part.starts_with('0'))
                || !part.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(format!("invalid numeric version part {part:?} in {input:?}"));
            }
            part.parse::<u64>()
                .map_err(|_| format!("numeric version part {part:?} is too large"))
        };
        Ok(Self {
            major: parse_number(parts[0])?,
            minor: parse_number(parts[1])?,
            patch: parse_number(parts[2])?,
            pre: prerelease,
            build,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    fn same_triplet(&self, other: &Self) -> bool {
        self.major == other.major && self.minor == other.minor && self.patch == other.patch
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            formatter.write_str("-")?;
            for (index, item) in self.pre.iter().enumerate() {
                if index > 0 {
                    formatter.write_str(".")?;
                }
                match item {
                    PreRelease::Numeric(value) => write!(formatter, "{value}")?,
                    PreRelease::Alpha(value) => formatter.write_str(value)?,
                }
            }
        }
        if !self.build.is_empty() {
            write!(formatter, "+{}", self.build)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
enum Comparator {
    Any,
    Exact(Version),
    Greater(Version),
    GreaterEq(Version),
    Less(Version),
    LessEq(Version),
}

impl Comparator {
    fn matches(&self, version: &Version) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(expected) => version.cmp(expected) == Ordering::Equal,
            Self::Greater(bound) => version > bound,
            Self::GreaterEq(bound) => version >= bound,
            Self::Less(bound) => version < bound,
            Self::LessEq(bound) => version <= bound,
        }
    }

    fn version(&self) -> Option<&Version> {
        match self {
            Self::Any => None,
            Self::Exact(version)
            | Self::Greater(version)
            | Self::GreaterEq(version)
            | Self::Less(version)
            | Self::LessEq(version) => Some(version),
        }
    }
}

#[derive(Clone, Debug)]
pub struct VersionReq {
    comparators: Vec<Comparator>,
}

impl VersionReq {
    pub fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();
        if input.is_empty() {
            return Ok(Self {
                comparators: vec![Comparator::Any],
            });
        }
        let mut tokens = Vec::new();
        for clause in input.split(',') {
            let clause = clause.trim();
            if clause.is_empty() {
                continue;
            }
            let pieces: Vec<&str> = clause.split_whitespace().collect();
            let mut index = 0;
            while index < pieces.len() {
                let mut token = pieces[index].to_owned();
                if matches!(token.as_str(), ">=" | "<=" | ">" | "<" | "=" | "^" | "~")
                    && index + 1 < pieces.len()
                {
                    token.push_str(pieces[index + 1]);
                    index += 2;
                } else {
                    index += 1;
                }
                tokens.push(token);
            }
        }
        if tokens.is_empty() {
            return Err(format!("invalid version requirement {input:?}"));
        }
        let mut comparators = Vec::new();
        for token in tokens {
            comparators.extend(parse_comparator(&token)?);
        }
        Ok(Self { comparators })
    }

    pub fn matches(&self, version: &Version) -> bool {
        if !self
            .comparators
            .iter()
            .all(|comparator| comparator.matches(version))
        {
            return false;
        }
        if version.is_prerelease() {
            return self.comparators.iter().any(|comparator| {
                comparator
                    .version()
                    .is_some_and(|bound| bound.is_prerelease() && bound.same_triplet(version))
            });
        }
        true
    }
}

fn parse_comparator(token: &str) -> Result<Vec<Comparator>, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("empty version comparator".to_owned());
    }
    let (operator, rest) = if let Some(rest) = token.strip_prefix(">=") {
        (">=", rest)
    } else if let Some(rest) = token.strip_prefix("<=") {
        ("<=", rest)
    } else if let Some(rest) = token.strip_prefix('>') {
        (">", rest)
    } else if let Some(rest) = token.strip_prefix('<') {
        ("<", rest)
    } else if let Some(rest) = token.strip_prefix('=') {
        ("=", rest)
    } else if let Some(rest) = token.strip_prefix('^') {
        ("^", rest)
    } else if let Some(rest) = token.strip_prefix('~') {
        ("~", rest)
    } else {
        ("bare", token)
    };
    let rest = rest.trim();
    if rest.is_empty() {
        return Err(format!("version comparator {token:?} is missing a version"));
    }
    if matches!(rest, "*" | "x" | "X") {
        if matches!(operator, "bare" | "=" | "^") {
            return Ok(vec![Comparator::Any]);
        }
        return Err(format!("wildcard is not valid after {operator:?}"));
    }
    let (without_build, prerelease_text) = match rest.split_once('+') {
        Some((left, right)) => {
            if right.is_empty()
                || !right.split('.').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                })
            {
                return Err(format!("invalid requirement build metadata in {token:?}"));
            }
            (left, split_prerelease(left)?)
        }
        None => (rest, split_prerelease(rest)?),
    };
    let core_only = without_build.split('-').next().unwrap_or(without_build);
    let parts: Vec<&str> = core_only.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Err(format!("invalid version requirement {token:?}"));
    }
    let mut numbers = Vec::new();
    let mut wildcard_at = None;
    for (index, part) in parts.iter().enumerate() {
        if matches!(*part, "*" | "x" | "X") {
            wildcard_at = Some(index);
            break;
        }
        if part.is_empty()
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(format!("invalid version requirement {token:?}"));
        }
        let number = part
            .parse::<u64>()
            .map_err(|_| format!("version requirement {token:?} is too large"))?;
        numbers.push(number);
    }
    if let Some(index) = wildcard_at
        && parts[index + 1..]
            .iter()
            .any(|part| !matches!(*part, "*" | "x" | "X"))
    {
        return Err(format!("wildcard must be the final version component in {token:?}"));
    }
    if !prerelease_text.is_empty() && (numbers.len() < 3 || wildcard_at.is_some()) {
        return Err(format!("prerelease requires a complete version in {token:?}"));
    }
    let lower = Version {
        major: numbers.first().copied().unwrap_or(0),
        minor: numbers.get(1).copied().unwrap_or(0),
        patch: numbers.get(2).copied().unwrap_or(0),
        pre: prerelease_text,
        build: String::new(),
    };
    let major_wildcard = wildcard_at == Some(0);
    let minor_wildcard = wildcard_at == Some(1);
    let patch_wildcard = wildcard_at == Some(2);
    if major_wildcard {
        return Ok(vec![Comparator::Any]);
    }
    let partial = numbers.len() < 3 || wildcard_at.is_some();
    if minor_wildcard || (partial && numbers.len() == 1 && matches!(operator, "=" | "bare" | "^" | "~")) {
        let upper = Version {
            major: lower.major.checked_add(1).ok_or("version overflow")?,
            minor: 0,
            patch: 0,
            pre: Vec::new(),
            build: String::new(),
        };
        return Ok(vec![
            Comparator::GreaterEq(lower),
            Comparator::Less(upper),
        ]);
    }
    if patch_wildcard || (partial && numbers.len() == 2 && matches!(operator, "=" | "bare" | "^" | "~")) {
        if matches!(operator, "bare" | "^") && !patch_wildcard {
            return Ok(caret_bounds(lower, numbers.len()));
        }
        let upper = Version {
            major: lower.major,
            minor: lower.minor.checked_add(1).ok_or("version overflow")?,
            patch: 0,
            pre: Vec::new(),
            build: String::new(),
        };
        return Ok(vec![
            Comparator::GreaterEq(lower),
            Comparator::Less(upper),
        ]);
    }
    match operator {
        "=" => Ok(vec![Comparator::Exact(lower)]),
        ">" if partial => {
            let next = next_partial(lower, numbers.len());
            Ok(vec![Comparator::GreaterEq(next)])
        }
        ">=" => Ok(vec![Comparator::GreaterEq(lower)]),
        ">" => Ok(vec![Comparator::Greater(lower)]),
        "<" => Ok(vec![Comparator::Less(lower)]),
        "<=" if partial => {
            let upper = next_partial(lower, numbers.len());
            Ok(vec![Comparator::Less(upper)])
        }
        "<=" => Ok(vec![Comparator::LessEq(lower)]),
        "^" => Ok(caret_bounds(lower, numbers.len())),
        "~" => Ok(tilde_bounds(lower)),
        "bare" => Ok(caret_bounds(lower, numbers.len())),
        other => Err(format!("unsupported version operator {other:?}")),
    }
}

fn split_prerelease(text: &str) -> Result<Vec<PreRelease>, String> {
    let Some((_, pre)) = text.split_once('-') else {
        return Ok(Vec::new());
    };
    let mut values = Vec::new();
    for part in pre.split('.') {
        values.push(PreRelease::parse(part)?);
    }
    Ok(values)
}

fn next_partial(lower: Version, parts: usize) -> Version {
    match parts {
        1 => Version {
            major: lower.major.saturating_add(1),
            minor: 0,
            patch: 0,
            pre: Vec::new(),
            build: String::new(),
        },
        2 => Version {
            major: lower.major,
            minor: lower.minor.saturating_add(1),
            patch: 0,
            pre: Vec::new(),
            build: String::new(),
        },
        _ => Version {
            major: lower.major,
            minor: lower.minor,
            patch: lower.patch.saturating_add(1),
            pre: Vec::new(),
            build: String::new(),
        },
    }
}

fn caret_bounds(lower: Version, parts: usize) -> Vec<Comparator> {
    let upper = if lower.major > 0 {
        Version {
            major: lower.major.saturating_add(1),
            minor: 0,
            patch: 0,
            pre: Vec::new(),
            build: String::new(),
        }
    } else if lower.minor > 0 || parts >= 2 {
        Version {
            major: 0,
            minor: lower.minor.saturating_add(1),
            patch: 0,
            pre: Vec::new(),
            build: String::new(),
        }
    } else if parts >= 3 {
        Version {
            major: 0,
            minor: 0,
            patch: lower.patch.saturating_add(1),
            pre: Vec::new(),
            build: String::new(),
        }
    } else {
        Version {
            major: 0,
            minor: 1,
            patch: 0,
            pre: Vec::new(),
            build: String::new(),
        }
    };
    vec![
        Comparator::GreaterEq(lower),
        Comparator::Less(upper),
    ]
}

fn tilde_bounds(lower: Version) -> Vec<Comparator> {
    let upper = Version {
        major: lower.major,
        minor: lower.minor.saturating_add(1),
        patch: 0,
        pre: Vec::new(),
        build: String::new(),
    };
    vec![
        Comparator::GreaterEq(lower),
        Comparator::Less(upper),
    ]
}


