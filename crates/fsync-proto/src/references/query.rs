//! A selection is restricted to one collection lifetime and one approved
//! relation. Only the integer projection declared by the owner is comparable.
use super::*;

/// The scan bound applies to candidates, even when none match.
pub const QUERY_ROWS: usize = 2048;

record! {
    /// Equality by default, or an inclusive range on an ordered field.
    Predicate {
        /// The public field alias in the relation declaration.
        field: RefId,
        /// The exact value or lower bound.
        low: i64,
        /// Inclusive upper bound. Even a one-point range requires ordering consent.
        high: Option<i64>,
    }
}

impl Predicate {
    /// Check both the operator and its arguments before transmitting a filter.
    pub fn allowed(&self, policy: &Policy) -> bool {
        policy.accepts(&[])
            && policy.fields.iter().any(|f| {
                self.field == f.id
                    && (f.low..=f.high).contains(&self.low)
                    && self.high.is_none_or(|high| {
                        f.comparison == Comparison::Ordered && (self.low..=f.high).contains(&high)
                    })
            })
    }

    /// A missing field never compares equal, even when the operand is zero.
    pub fn matches(&self, public: &[Value]) -> bool {
        public.iter().any(|v| {
            v.field == self.field && (self.low..=self.high.unwrap_or(self.low)).contains(&v.value)
        })
    }
}

record! {
    /// One page of a collection index at an exact library position.
    SelectLinks {
        /// Feature version.
        minimum: u16,
        /// Approved library.
        library: LibraryId,
        /// Collection lifetime.
        collection: Endpoint,
        /// Signed relation declaration.
        policy: RefId,
        /// Exact journal position, common to every page.
        cut: u64,
        /// Optional test of current public attributes.
        predicate: Option<Predicate>,
        /// Suppress identities and return just the number of live matches.
        count_only: bool,
        /// Candidate budget from 1 through QUERY_ROWS, constant for this query.
        limit: u16,
        /// Opaque continuation, absent on the first request.
        cursor: Option<Bytes>,
    }
}

record! {
    /// A filtered result is a hint until checked against signed coverage.
    LinkPage {
        /// Exact journal position.
        cut: u64,
        /// Live matching links on this page.
        matched: u16,
        /// Matching association IDs in object order, empty for counts.
        links: Vec<RefId>,
        /// Continue even if no links matched this page.
        next: Option<Bytes>,
    }
}

#[test]
fn a_comparison_requires_a_declared_operator_and_range() {
    let field = RefId([7; 16]);
    let mut policy = Policy {
        id: RefId([1; 16]),
        access: Access::Index,
        fields: vec![Field {
            id: field,
            comparison: Comparison::Equal,
            low: -4,
            high: 9,
        }],
    };
    let exact = Predicate {
        field,
        low: 0,
        high: None,
    };
    assert!(exact.allowed(&policy));
    assert!(!exact.matches(&[]));
    assert!(
        !Predicate {
            field: RefId([2; 16]),
            ..exact
        }
        .allowed(&policy)
    );
    assert!(!Predicate { low: 10, ..exact }.allowed(&policy));
    assert!(
        !Predicate {
            high: Some(0),
            ..exact
        }
        .allowed(&policy)
    );
    policy.fields[0].comparison = Comparison::Ordered;
    for (low, high) in [(-5, 0), (-4, 10), (8, 7)] {
        assert!(
            !Predicate {
                field,
                low,
                high: Some(high)
            }
            .allowed(&policy)
        );
    }
    let range = Predicate {
        field,
        low: -2,
        high: Some(8),
    };
    assert!(range.allowed(&policy));
    for value in -4..=9 {
        assert_eq!(
            range.matches(&[Value { field, value }]),
            (-2..=8).contains(&value)
        );
    }
    assert_eq!(
        crate::from_slice::<Predicate>(&range.to_cbor()).unwrap(),
        range
    );
}
