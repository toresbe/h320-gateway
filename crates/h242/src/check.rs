//! Checks a sent BAS sequence against the H.242 capability set rules
//! (§15, Appendix VIII): a set is a marker followed by at least one
//! capability; two markers never sit in consecutive BAS positions; no
//! value repeats within a set; repetitions of a set are unchanged; and the
//! last set before a command is closed by a marker.

use h221::BasCode;

use crate::parse::{parse_all, BasItem};

pub fn check_bas_sequence(codes: &[BasCode]) -> Result<(), String> {
    let mut in_set = false;
    let mut set: Vec<BasItem> = Vec::new();
    let mut last_set: Option<Vec<BasItem>> = None;
    let mut prev_mark = false;
    for (k, item) in parse_all(codes).into_iter().enumerate() {
        match item {
            BasItem::CapMark => {
                if prev_mark {
                    return Err(format!("item {k}: two markers in a row"));
                }
                if in_set && !set.is_empty() {
                    if let Some(prev) = &last_set {
                        if *prev != set {
                            return Err(format!(
                                "item {k}: set changed without a command in between"
                            ));
                        }
                    }
                    last_set = Some(std::mem::take(&mut set));
                }
                in_set = true;
                prev_mark = true;
                continue;
            }
            ref i if i.is_capability() => {
                if !in_set {
                    return Err(format!("item {k}: capability {i:?} outside a set"));
                }
                let is_mpi = matches!(i, BasItem::Capability(c) if c.0 >> 5 == 0b101 && (22..=25).contains(&c.value()));
                if set.contains(i) && !is_mpi {
                    return Err(format!("item {k}: {i:?} repeated within a set"));
                }
                set.push(i.clone());
            }
            ref other => {
                if in_set && !set.is_empty() {
                    return Err(format!(
                        "item {k}: {other:?} ends a set without a closing marker"
                    ));
                }
                in_set = false;
                last_set = None;
            }
        }
        prev_mark = false;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codes::*;

    #[test]
    fn accepts_a_proper_exchange() {
        let seq = [
            CAP_MARK,
            CAP_ALAW,
            CAP_G722_48,
            CAP_MARK,
            CAP_ALAW,
            CAP_G722_48,
            CAP_MARK,
            AUDIO_G722_48,
            VCU,
        ];
        assert_eq!(check_bas_sequence(&seq), Ok(()));
    }

    #[test]
    fn rejects_broken_sequences() {
        assert!(check_bas_sequence(&[CAP_MARK, CAP_MARK, CAP_ALAW]).is_err());
        assert!(check_bas_sequence(&[CAP_MARK, CAP_ALAW, AUDIO_G728]).is_err());
        assert!(check_bas_sequence(&[CAP_ALAW]).is_err());
        assert!(check_bas_sequence(&[CAP_MARK, CAP_ALAW, CAP_ALAW, CAP_MARK]).is_err());
        assert!(check_bas_sequence(&[CAP_MARK, CAP_ALAW, CAP_MARK, CAP_ULAW, CAP_MARK]).is_err());
        assert_eq!(
            check_bas_sequence(&[
                CAP_MARK,
                CAP_ALAW,
                CAP_MARK,
                AUDIO_ALAW_0F,
                CAP_MARK,
                CAP_ULAW,
                CAP_MARK
            ]),
            Ok(())
        );
    }
}
