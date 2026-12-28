use bitcoin::Transaction;
use bitcoin::consensus::deserialize;
use bitcoin::hashes::{Hash as _, HashEngine as _, sha256d};

/// Deeper than the tree of any block, or of every block there will be.
const MAX_DEPTH: usize = 32;

/// How long a transaction has to be for an inner node, two hashes side by side, to pass for one.
pub(crate) const INNER_NODE_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flaw {
    /// The tree repeats its last hash only on the right, to fill a row. CVE-2012-2459.
    RepeatedOnTheLeft,
    /// It could be a transaction whose halves pass for txids. CVE-2017-12842.
    ReadsAsTransaction,
    WrongPosition,
}

/// The root that `branch` leads to from the leaf at `position`.
///
/// `can_be_tx` is false when an inner node that reads as a transaction gives the branch away. One in
/// a billion honest ones does by chance.
pub(crate) fn root_of(
    leaf: sha256d::Hash,
    position: u32,
    branch: &[sha256d::Hash],
    can_be_tx: bool,
) -> Result<sha256d::Hash, Flaw> {
    if branch.len() > MAX_DEPTH {
        return Err(Flaw::WrongPosition);
    }
    let mut node = leaf;
    let mut position = position;
    for sibling in branch {
        let is_right = position & 1 == 1;
        if is_right && *sibling == node {
            return Err(Flaw::RepeatedOnTheLeft);
        }
        let (left, right) = if is_right { (*sibling, node) } else { (node, *sibling) };
        let mut inner = [0; INNER_NODE_BYTES];
        inner[..32].copy_from_slice(left.as_byte_array());
        inner[32..].copy_from_slice(right.as_byte_array());
        if !can_be_tx && deserialize::<Transaction>(&inner).is_ok() {
            return Err(Flaw::ReadsAsTransaction);
        }
        let mut engine = sha256d::Hash::engine();
        engine.input(&inner);
        node = sha256d::Hash::from_engine(engine);
        position >>= 1;
    }
    if position == 0 { Ok(node) } else { Err(Flaw::WrongPosition) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(text: &str) -> sha256d::Hash {
        text.parse().expect("a hash")
    }

    /// From Electrum's `TestVerifier_CVE_2012_2459`, out of testnet block 4,909,055 with its three
    /// transactions.
    #[test]
    fn a_hash_repeats_on_the_right_and_never_on_the_left() {
        let txid = hash("9b2c7e407188465594832cfbe84c9758029084527c855ea29a16603e5d1c51b6");
        let branch =
            [txid, hash("a8484ccbaa74ffa060d0a500f7ce3ea4953beace18df8384024dfa9290385b1c")];
        let root = hash("3465af659f6438b133c6d980accbb61b7be43f8ad899e40054e33b37aecba28e");
        assert_eq!(root_of(txid, 2, &branch, false), Ok(root));
        assert_eq!(root_of(txid, 3, &branch, false), Err(Flaw::RepeatedOnTheLeft));
        assert_eq!(root_of(txid, 6, &branch, false), Err(Flaw::WrongPosition));
        assert_eq!(root_of(txid, 0, &[txid; MAX_DEPTH + 1], true), Err(Flaw::WrongPosition));
    }

    /// From Electrum's `TestVerifier_CVE_2017_12842`.
    #[test]
    fn half_of_a_transaction_never_passes_for_a_txid() {
        let tx = hex::decode(
            "0200000001cb659c5528311901a7aada7db817bd6e3ce2f05d1c62c385b7caadb65fac75201234000000fa\
             bcdefa01abcd1234010000000405060708fabcdefa",
        )
        .expect("hex");
        assert_eq!(tx.len(), INNER_NODE_BYTES);
        let branch = [
            "f2994fd4546086b21b4916b76cf901afb5c4db1c3ecbfc91d6f4cae1186dfe12",
            "6b65935528311901c7acda7db817bd6e3ce2f05d1c62c385b7caadb65fac7520",
        ]
        .map(hash);
        let root = hash("11dbac015b6969ea75509dd1250f33c04ec4d562c2d895de139a65f62f808254");
        assert_eq!(root_of(sha256d::Hash::hash(&tx), 3, &branch, false), Ok(root));

        let half = |bytes: &[u8]| sha256d::Hash::from_slice(bytes).expect("32 bytes");
        let (left, right) = (half(&tx[..32]), half(&tx[32..]));
        for (txid, sibling, position) in [(left, right, 6), (right, left, 7)] {
            let forged = [&[sibling], branch.as_slice()].concat();
            let read = root_of(txid, position, &forged, false);
            assert_eq!(read, Err(Flaw::ReadsAsTransaction));
            assert_eq!(root_of(txid, position, &forged, true), Ok(root), "but for that check");
        }
    }
}
