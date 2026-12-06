//! Checks a sent BAS sequence against the H.242 capability set rules
//! (ETS 300 143 §5.1.9): a set is a marker followed by at least one
//! capability; two markers never sit in consecutive BAS positions; and the
//! last set before a command is closed by a marker.

use h221::BasCode;

use crate::parse::{parse_all, BasItem};

pub fn check_bas_sequence(codes: &[BasCode]) -> Result<(), String> {
    let mut in_set = false;
    let mut set_len = 0usize;
    let mut prev_mark = false;
    for (k, item) in parse_all(codes).into_iter().enumerate() {
        match item {
            BasItem::CapMark => {
                if prev_mark {
                    return Err(format!("item {k}: two markers in a row"));
                }
                in_set = true;
                set_len = 0;
                prev_mark = true;
                continue;
            }
            ref i if i.is_capability() => {
                if !in_set {
                    return Err(format!("item {k}: capability {i:?} outside a set"));
                }
                set_len += 1;
            }
            ref other => {
                if in_set && set_len > 0 {
                    return Err(format!(
                        "item {k}: {other:?} ends a set without a closing marker"
                    ));
                }
                in_set = false;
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
    }
}
