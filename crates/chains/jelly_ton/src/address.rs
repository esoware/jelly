use jelly_core::{Address, AddressCodec, AddressError};
use tonlib_core::types::TonAddress;
use url::form_urlencoded;

use crate::config::{CHAIN, MAX_COMMENT_BYTES};

pub(crate) const CODEC: &dyn AddressCodec = &TonCodec;

#[derive(Debug)]
struct TonCodec;

impl AddressCodec for TonCodec {
    /// A raw address stays raw, since it has no bounce flag and the recipient's state picks
    /// one at send time.
    fn validate(&self, value: &str) -> Result<Address, AddressError> {
        let destination = TonDestination::parse(value)?;
        Ok(Address::assume_canonical(CHAIN, destination.spelling()))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TonDestination {
    pub(crate) address: TonAddress,
    pub(crate) is_bounceable: Option<bool>,
    pub(crate) comment: Option<String>,
}

impl TonDestination {
    pub(crate) fn parse(value: &str) -> Result<Self, AddressError> {
        let invalid = AddressError::Invalid { chain: CHAIN };
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(AddressError::Empty { chain: CHAIN });
        }
        let (target, query) = match trimmed.strip_prefix("ton://transfer/") {
            Some(rest) => rest.split_once('?').unwrap_or((rest, "")),
            None => (trimmed, ""),
        };
        let mut comment = None;
        for (key, value) in form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "text" if comment.is_none() && value.len() <= MAX_COMMENT_BYTES => {
                    comment = Some(value.into_owned());
                }
                "amount"
                    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) => {}
                _ => return Err(AddressError::UnsupportedRequest { chain: CHAIN }),
            }
        }
        let (address, is_bounceable) = if let Some((workchain, _)) = target.split_once(':') {
            if !matches!(workchain, "0" | "-1") {
                return Err(AddressError::WrongNetwork { chain: CHAIN });
            }
            (TonAddress::from_hex_str(target).map_err(|_| invalid)?, None)
        } else {
            let (address, is_non_bounceable, is_testnet) =
                TonAddress::from_base64_url_flags(target)
                    .or_else(|_| TonAddress::from_base64_std_flags(target))
                    .map_err(|_| invalid)?;
            if is_testnet {
                return Err(AddressError::WrongNetwork { chain: CHAIN });
            }
            (address, Some(!is_non_bounceable))
        };
        if !matches!(address.workchain, 0 | -1) {
            return Err(AddressError::WrongNetwork { chain: CHAIN });
        }
        let comment = comment.filter(|comment| !comment.is_empty());
        Ok(Self { address, is_bounceable, comment })
    }

    pub(crate) fn spelling(&self) -> String {
        match self.is_bounceable {
            Some(is_bounceable) => self.address.to_base64_url_flags(!is_bounceable, false),
            None => self.address.to_hex(),
        }
    }
}

pub(crate) fn non_bounceable(address: &TonAddress) -> String {
    address.to_base64_url_flags(true, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::{Version, ton_wallet, wallet_address};

    #[test]
    fn friendly_flags_and_raw_addresses_preserve_the_account() {
        let address = ton_wallet(&[1; 32], Version::V5r1).address;
        for is_non_bounceable in [false, true] {
            let friendly = address.to_base64_url_flags(is_non_bounceable, false);
            assert_eq!(
                TonDestination::parse(&friendly).unwrap(),
                TonDestination {
                    address: address.clone(),
                    is_bounceable: Some(!is_non_bounceable),
                    comment: None
                }
            );
            assert_eq!(
                TonDestination::parse(&address.to_base64_url_flags(is_non_bounceable, true)),
                Err(AddressError::WrongNetwork { chain: CHAIN })
            );
        }
        let raw = TonDestination::parse(&address.to_hex()).unwrap();
        assert_eq!((raw.address.clone(), raw.is_bounceable), (address.clone(), None));
        assert_eq!(raw.spelling(), address.to_hex());
        assert_eq!(CODEC.validate(&address.to_hex()).unwrap().value(), address.to_hex());
    }

    /// wallet-core's `ton_address.rs`.
    #[test]
    fn a_published_address_is_read_and_one_with_any_part_wrong_is_refused() {
        for (value, spelling) in [
            (
                "Ef8JfFPRpHBV_tZpCurvxMJW69nt2js3SuGEWojGnOpCVPRe",
                "Ef8JfFPRpHBV_tZpCurvxMJW69nt2js3SuGEWojGnOpCVPRe",
            ),
            (
                "Ef_drj6m7jcME0fWTA-OwFC-6F0Le2SuOUQ6ibRc3Vz8HL8H",
                "Ef_drj6m7jcME0fWTA-OwFC-6F0Le2SuOUQ6ibRc3Vz8HL8H",
            ),
            (
                "-1:8a8627861a5dd96c9db3ce0807b122da5ed473934ce7568a5b4b1c361cbb28ae",
                "-1:8a8627861a5dd96c9db3ce0807b122da5ed473934ce7568a5b4b1c361cbb28ae",
            ),
            (
                "EQAN6Dr3vziti1Kp9D3aEFqJX4bBVfCaV57Z+9jwKTBXICv8",
                "EQAN6Dr3vziti1Kp9D3aEFqJX4bBVfCaV57Z-9jwKTBXICv8",
            ),
            (
                "EQCmGW+z+UL00FmnhWaMvJq/i86YY5GlJP3uJW19KC5Tzq4C",
                "EQCmGW-z-UL00FmnhWaMvJq_i86YY5GlJP3uJW19KC5Tzq4C",
            ),
        ] {
            assert_eq!(CODEC.validate(value).unwrap().value(), spelling);
        }
        let invalid = AddressError::Invalid { chain: CHAIN };
        let wrong_network = AddressError::WrongNetwork { chain: CHAIN };
        for (value, refusal, what) in [
            ("EQIcIZpPoMnWXd8FbC1KaLtcyIgVUlwsbFK_3P6f5uf_YyzoE", invalid, "49 characters"),
            ("EQIcIZpPoMnWXd8FbC1KaLtcyIgVUlwsbFK_3P6f5uf_YyE", invalid, "47 characters"),
            ("EQIcIZpPoMnWXd8FbC1KaLtcyIgVUlwsbFK_3P6f5uf_Yyw=", invalid, "padding"),
            (
                "1:0ccd5119f27f7fe4614476c34f7e5e93c7ae098e577cf2012f8b8043165cb809",
                wrong_network,
                "workchain 1",
            ),
            ("EQEMzVEZ8n9_5GFEdsNPfl6Tx64Jjld88gEvi4BDFly4CSyl", wrong_network, "workchain 1"),
            (
                "-2:e0e98cfcf743292298ad9e379a3c2e6401797b9cbfc0fe98b4e14fd0ce07ecdf",
                wrong_network,
                "workchain -2",
            ),
            ("Ef7g6Yz890MpIpitnjeaPC5kAXl7nL_A_pi04U_Qzgfs3-Cj", wrong_network, "workchain -2"),
            ("MwCKhieGGl3ZbJ2zzggHsSLaXtRzk0znVopbSxw2HLsorsn8", invalid, "tag 0x33"),
            ("swCKhieGGl3ZbJ2zzggHsSLaXtRzk0znVopbSxw2HLsornJ2", invalid, "tag 0xb3"),
            ("EQCKhieGGl3ZbJ2zzggHsSLaXtRzk0znVopbSxw2HLsormVH", invalid, "swapped checksum"),
            ("EQCKhieGGl3ZbJ2zzggHsSLaXtRzk0znVopbSxw2HLsorpcF", invalid, "wrong checksum"),
        ] {
            assert_eq!(CODEC.validate(value), Err(refusal), "{what}: {value}");
        }
    }

    #[test]
    fn a_payment_request_keeps_its_comment_and_refuses_fields_it_cannot_honor() {
        let address = wallet_address(&[1; 32], Version::V5r1);
        let request = format!("ton://transfer/{address}?amount=123&text=order%207");
        assert_eq!(TonDestination::parse(&request).unwrap().comment.as_deref(), Some("order 7"));
        for query in ["bin=AAAA", "init=AAAA", "text=one&text=two", "amount=-1"] {
            assert_eq!(
                TonDestination::parse(&format!("ton://transfer/{address}?{query}")),
                Err(AddressError::UnsupportedRequest { chain: CHAIN }),
                "{query}"
            );
        }
    }
}
