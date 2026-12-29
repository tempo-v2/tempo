//! Only the issuing operation supplies purpose. Presentation and Queue
//! selection facts never enter this decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Learning,
    Practice,
    Ungraded,
}

impl Purpose {
    pub(crate) fn grades(self, passed: bool) -> bool {
        match self {
            Self::Learning => true,
            Self::Practice => !passed,
            Self::Ungraded => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Purpose::*;

    #[test]
    fn only_learning_grades_success_and_guidance_never_grades() {
        for passed in [true, false] {
            assert_eq!(Practice.grades(passed), !passed);
            assert!(Learning.grades(passed));
            assert!(!Ungraded.grades(passed));
        }
    }
}
