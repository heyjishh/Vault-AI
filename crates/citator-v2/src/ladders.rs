//! Ladder registry: forum orderings as DATA TABLES.
//!
//! Adding a domain means adding a row to [`LADDERS`], not touching any
//! resolution logic. A ladder lists forums lowest first. The Supreme Court
//! is the top of every ladder and the only all-India forum.
//!
//! Two special ladders are not forum hierarchies at all and are handled by
//! the jurisdiction rules, not by rank:
//! - Persuasive forums (foreign / international / arbitral) appear in no
//!   ladder: they can never outrank a domestic forum.
//! - AAR / AAAR appear in the tax advance-ruling ladder, but their rulings
//!   bind only the applicant (see `conclude`).

use crate::types::{Domain, Forum};

/// One domain ladder: forums lowest first.
#[derive(Debug, Clone, Copy)]
pub struct Ladder {
    pub domain: Domain,
    pub forums: &'static [Forum],
}

/// The registry. Lowest forum first in each row.
pub static LADDERS: &[Ladder] = &[
    Ladder {
        domain: Domain::GeneralCivil,
        forums: &[
            Forum::DistrictCourt,
            Forum::HighCourt,
            Forum::SupremeCourt,
        ],
    },
    Ladder {
        domain: Domain::Criminal,
        forums: &[
            Forum::Magistrate,
            Forum::SessionsCourt,
            Forum::HighCourt,
            Forum::SupremeCourt,
        ],
    },
    // Tax has two tracks; both end at HC -> SC.
    Ladder {
        domain: Domain::Tax,
        forums: &[
            Forum::Itat,
            Forum::HighCourt,
            Forum::SupremeCourt,
        ],
    },
    Ladder {
        domain: Domain::Tax,
        forums: &[
            Forum::Aar,
            Forum::Aaar,
            Forum::HighCourt,
            Forum::SupremeCourt,
        ],
    },
    Ladder {
        domain: Domain::Company,
        forums: &[Forum::Nclt, Forum::Nclat, Forum::SupremeCourt],
    },
    Ladder {
        domain: Domain::Competition,
        forums: &[Forum::Cci, Forum::Nclat, Forum::SupremeCourt],
    },
    Ladder {
        domain: Domain::Securities,
        forums: &[Forum::Sat, Forum::SupremeCourt],
    },
    Ladder {
        domain: Domain::Consumer,
        forums: &[
            Forum::DistrictCommission,
            Forum::StateCommission,
            Forum::Ncdrc,
            Forum::SupremeCourt,
        ],
    },
    Ladder {
        domain: Domain::Service,
        forums: &[
            Forum::Cat,
            Forum::HighCourt,
            Forum::SupremeCourt,
        ],
    },
    Ladder {
        domain: Domain::Environment,
        forums: &[Forum::Ngt, Forum::SupremeCourt],
    },
];

/// All ladders for a domain (tax has two tracks).
pub fn ladders_for(domain: Domain) -> Vec<&'static Ladder> {
    LADDERS.iter().filter(|l| l.domain == domain).collect()
}

/// Rank of a forum within a domain: the highest index across the domain's
/// ladders that contain it. None when the forum appears in no ladder for
/// this domain (persuasive forums, unknown forums).
pub fn rank_in_domain(forum: Forum, domain: Domain) -> Option<usize> {
    let mut best: Option<usize> = None;
    for ladder in LADDERS.iter().filter(|l| l.domain == domain) {
        if let Some(pos) = ladder.forums.iter().position(|f| *f == forum) {
            best = Some(best.map_or(pos, |b: usize| b.max(pos)));
        }
    }
    best
}

/// True when `upper` sits above `lower` in some ladder of the domain.
/// Used for chain validity: an appellate step must go upward.
pub fn is_above(upper: Forum, lower: Forum, domain: Domain) -> bool {
    match (rank_in_domain(upper, domain), rank_in_domain(lower, domain)) {
        (Some(u), Some(l)) => u > l,
        _ => false,
    }
}

/// True when the two forums share at least one ladder of the domain
/// (i.e. the same appellate track).
pub fn same_track(a: Forum, b: Forum, domain: Domain) -> bool {
    LADDERS
        .iter()
        .filter(|l| l.domain == domain)
        .any(|l| l.forums.contains(&a) && l.forums.contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_specified_ladder_exists_and_orders() {
        // General civil: District -> HC -> SC.
        assert!(is_above(Forum::HighCourt, Forum::DistrictCourt, Domain::GeneralCivil));
        assert!(is_above(Forum::SupremeCourt, Forum::HighCourt, Domain::GeneralCivil));
        assert!(!is_above(Forum::DistrictCourt, Forum::HighCourt, Domain::GeneralCivil));

        // Criminal: Magistrate -> Sessions -> HC -> SC.
        assert!(is_above(Forum::SessionsCourt, Forum::Magistrate, Domain::Criminal));
        assert!(is_above(Forum::SupremeCourt, Forum::SessionsCourt, Domain::Criminal));

        // Tax tribunal track: ITAT -> HC -> SC.
        assert!(is_above(Forum::HighCourt, Forum::Itat, Domain::Tax));
        assert!(is_above(Forum::SupremeCourt, Forum::Itat, Domain::Tax));

        // Tax advance-ruling track: AAR -> AAAR -> HC -> SC.
        assert!(is_above(Forum::Aaar, Forum::Aar, Domain::Tax));
        assert!(is_above(Forum::HighCourt, Forum::Aaar, Domain::Tax));
        assert!(is_above(Forum::SupremeCourt, Forum::Aar, Domain::Tax));

        // Company: NCLT -> NCLAT -> SC.
        assert!(is_above(Forum::Nclat, Forum::Nclt, Domain::Company));
        assert!(is_above(Forum::SupremeCourt, Forum::Nclat, Domain::Company));

        // Competition: CCI -> NCLAT -> SC.
        assert!(is_above(Forum::Nclat, Forum::Cci, Domain::Competition));
        assert!(is_above(Forum::SupremeCourt, Forum::Cci, Domain::Competition));

        // Securities: SAT -> SC.
        assert!(is_above(Forum::SupremeCourt, Forum::Sat, Domain::Securities));

        // Consumer: District -> State -> NCDRC -> SC.
        assert!(is_above(Forum::StateCommission, Forum::DistrictCommission, Domain::Consumer));
        assert!(is_above(Forum::Ncdrc, Forum::StateCommission, Domain::Consumer));
        assert!(is_above(Forum::SupremeCourt, Forum::Ncdrc, Domain::Consumer));

        // Service: CAT -> HC -> SC.
        assert!(is_above(Forum::HighCourt, Forum::Cat, Domain::Service));
        assert!(is_above(Forum::SupremeCourt, Forum::Cat, Domain::Service));

        // Environment: NGT -> SC.
        assert!(is_above(Forum::SupremeCourt, Forum::Ngt, Domain::Environment));
    }

    #[test]
    fn persuasive_forums_have_no_rank() {
        assert_eq!(rank_in_domain(Forum::ForeignCourt, Domain::GeneralCivil), None);
        assert_eq!(rank_in_domain(Forum::ArbitralTribunal, Domain::Company), None);
        assert!(!is_above(Forum::ForeignCourt, Forum::DistrictCourt, Domain::GeneralCivil));
    }

    #[test]
    fn supreme_court_is_top_of_every_domain() {
        for domain in [
            Domain::GeneralCivil,
            Domain::Criminal,
            Domain::Tax,
            Domain::Company,
            Domain::Competition,
            Domain::Securities,
            Domain::Consumer,
            Domain::Service,
            Domain::Environment,
        ] {
            let rank = rank_in_domain(Forum::SupremeCourt, domain)
                .expect("SC must appear in every domain ladder");
            for ladder in ladders_for(domain) {
                assert_eq!(*ladder.forums.last().unwrap(), Forum::SupremeCourt);
                assert!(rank >= ladder.forums.len() - 1);
            }
        }
    }
}
