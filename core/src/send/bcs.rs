//! Small BCS primitives shared by the supported Aptos and Sui transfer layouts.

/// BCS's ULEB128 length or count.
pub(super) fn uleb(value: usize, out: &mut Vec<u8>) {
    super::leb128::write(value as u64, out);
}
pub(super) fn bytes(value: &[u8], out: &mut Vec<u8>) {
    uleb(value.len(), out);
    out.extend_from_slice(value);
}
