//! Canonical identity composition for fields of custom derived inputs.

use super::{
    Column, ExcelInputIdentity, InputIdentityEncoder, Matrix, MatrixRef, OptionalExcelValue, Row,
};

impl<T: ExcelInputIdentity> ExcelInputIdentity for Matrix<T> {
    fn encode_input_identity(&self, encoder: &mut InputIdentityEncoder) {
        encoder.u64(self.rows() as u64);
        encoder.u64(self.columns() as u64);
        T::__encode_slice_input_identity(self.as_slice(), encoder);
    }
}
impl<T: ExcelInputIdentity> ExcelInputIdentity for MatrixRef<'_, T> {
    fn encode_input_identity(&self, encoder: &mut InputIdentityEncoder) {
        encoder.u64(self.rows() as u64);
        encoder.u64(self.columns() as u64);
        T::__encode_slice_input_identity(self.as_slice(), encoder);
    }
}
impl<T: ExcelInputIdentity> ExcelInputIdentity for Vec<T> {
    fn encode_input_identity(&self, encoder: &mut InputIdentityEncoder) {
        encoder.u64(self.len() as u64);
        T::__encode_slice_input_identity(self.as_slice(), encoder);
    }
}
macro_rules! sequence_identity {
    ($ty:ident) => {
        impl<T: ExcelInputIdentity> ExcelInputIdentity for $ty<T> {
            fn encode_input_identity(&self, encoder: &mut InputIdentityEncoder) {
                encoder.u64(self.as_slice().len() as u64);
                T::__encode_slice_input_identity(self.as_slice(), encoder);
            }
        }
    };
}
sequence_identity!(Row);
sequence_identity!(Column);
impl<T: ExcelInputIdentity> ExcelInputIdentity for Option<T> {
    fn encode_input_identity(&self, encoder: &mut InputIdentityEncoder) {
        encoder.bool(self.is_some());
        if let Some(value) = self {
            value.encode_input_identity(encoder);
        }
    }
}
impl<T: ExcelInputIdentity> ExcelInputIdentity for OptionalExcelValue<T> {
    fn encode_input_identity(&self, encoder: &mut InputIdentityEncoder) {
        match self {
            Self::Missing => encoder.tag(0),
            Self::Blank => encoder.tag(1),
            Self::Value(value) => {
                encoder.tag(2);
                value.encode_input_identity(encoder);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_identity::InputFingerprintBuilder;

    #[test]
    fn bulk_f64_slice_identity_matches_elementwise_encoding() {
        let values: Vec<f64> = (0..64)
            .map(|i| if i == 0 { -0.0 } else { (i as f64) * 1.25 })
            .collect();
        let matrix = Matrix::new(8, 8, values.clone()).unwrap();
        let row = Row::new(values.clone()).unwrap();
        let column = Column::new(values.clone()).unwrap();

        let fingerprint_matrix = {
            let mut builder = InputFingerprintBuilder::new(1);
            builder
                .with_argument(0, "m", |enc| {
                    matrix.encode_input_identity(enc);
                    Ok(())
                })
                .unwrap();
            builder.finish().unwrap()
        };
        let fingerprint_manual_matrix = {
            let mut builder = InputFingerprintBuilder::new(1);
            builder
                .with_argument(0, "m", |enc| {
                    enc.u64(8);
                    enc.u64(8);
                    for &v in &values {
                        enc.f64(v);
                    }
                    Ok(())
                })
                .unwrap();
            builder.finish().unwrap()
        };
        assert_eq!(fingerprint_matrix, fingerprint_manual_matrix);

        for (label, fp) in [
            ("vec", {
                let mut b = InputFingerprintBuilder::new(1);
                b.with_argument(0, "v", |enc| {
                    values.encode_input_identity(enc);
                    Ok(())
                })
                .unwrap();
                b.finish().unwrap()
            }),
            ("row", {
                let mut b = InputFingerprintBuilder::new(1);
                b.with_argument(0, "v", |enc| {
                    row.encode_input_identity(enc);
                    Ok(())
                })
                .unwrap();
                b.finish().unwrap()
            }),
            ("col", {
                let mut b = InputFingerprintBuilder::new(1);
                b.with_argument(0, "v", |enc| {
                    column.encode_input_identity(enc);
                    Ok(())
                })
                .unwrap();
                b.finish().unwrap()
            }),
        ] {
            let manual = {
                let mut b = InputFingerprintBuilder::new(1);
                b.with_argument(0, "v", |enc| {
                    enc.u64(values.len() as u64);
                    for &v in &values {
                        enc.f64(v);
                    }
                    Ok(())
                })
                .unwrap();
                b.finish().unwrap()
            };
            assert_eq!(fp, manual, "{label} digest mismatch");
        }
    }
}
