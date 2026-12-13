//! Formula-handle return dispatch.

use super::ReturnContext;
use crate::XllResult;
use crate::handle::ExcelHandleObject;
use crate::value::FormulaInputMode;

impl<T: ExcelHandleObject> super::ExcelReturnSealed for crate::handle::HandleAlias<'_, T> {}

impl<'call, T: ExcelHandleObject> super::ExcelReturn for crate::handle::HandleAlias<'call, T> {
    type InputMode = FormulaInputMode;
    type Payload = crate::return_abi::XlScalarOutput;
    type ImplicitAbi = super::Xloper12Return;

    fn into_excel<S: crate::RtdSubscription, C: crate::RtdSourceCatalog<S>>(
        self,
        context: &mut ReturnContext<'_, '_, Self::InputMode, S, C>,
    ) -> XllResult<Self::Payload> {
        context
            .publish_existing_alias(|| Ok(self))
            .and_then(|token| crate::return_abi::XlScalarOutput::from_token(&token))
    }

    fn invoke<S: crate::RtdSubscription, C: crate::RtdSourceCatalog<S>>(
        context: &mut ReturnContext<'_, '_, Self::InputMode, S, C>,
        operation: impl FnOnce() -> XllResult<Self>,
    ) -> XllResult<Self::Payload> {
        context
            .publish_existing_alias(operation)
            .and_then(|token| crate::return_abi::XlScalarOutput::from_token(&token))
    }
}

impl<T: ExcelHandleObject> super::MainThreadReturn for crate::handle::HandleAlias<'_, T> {}
