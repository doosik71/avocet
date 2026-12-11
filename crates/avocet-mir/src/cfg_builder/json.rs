use super::*;

impl CfgFnBuilder<'_> {
    pub(super) fn check_decoded_json(&mut self, value: &MirOperand, ty: &Ty, span: ByteSpan) {
        let Ty::Result { ok, .. } = ty else { return };
        if !self.json_has_invariants(ok) {
            return;
        }
        let check = self.new_block("json.payload");
        let done = self.new_block("json.payload.done");
        self.set_terminator(MirTerminator::SwitchTry {
            scrutinee: value.clone(),
            ok_bb: check,
            err_bb: done,
        });
        self.switch_to(check);
        let payload = self.assign_temp(
            *ok.clone(),
            MirRvalue::VariantField {
                operand: value.clone(),
                index: 0,
            },
            span,
        );
        if let MirOperand::Place(place) = payload {
            self.check_json_record(&place, ok, span);
        }
        self.set_terminator(MirTerminator::Goto { target: done });
        self.switch_to(done);
    }

    fn json_has_invariants(&self, ty: &Ty) -> bool {
        self.ctx.struct_for_ty(ty).is_some_and(|record| {
            !record.invariants.is_empty()
                || record
                    .fields
                    .iter()
                    .any(|field| self.json_has_invariants(&field.ty))
        })
    }

    fn check_json_record(&mut self, place: &MirPlace, ty: &Ty, span: ByteSpan) {
        let Some(record) = self.ctx.struct_for_ty(ty) else {
            return;
        };
        let Ty::Named { name, .. } = ty else { return };
        for field in &record.fields {
            if self.json_has_invariants(&field.ty) {
                let field_place = MirPlace::Field {
                    base: Box::new(place.clone()),
                    field: field.name.clone(),
                };
                self.check_json_record(&field_place, &field.ty, span);
            }
        }
        for invariant in &record.invariants {
            self.push_inst(MirInst::ContractCheck {
                kind: ContractCheckKind::Invariant {
                    struct_name: name.clone(),
                    phase: InvariantPhase::Construct,
                },
                condition: strip_contract_keyword(&invariant.raw_text, "invariant"),
                target: Some(place.to_string()),
                operand: Some(MirOperand::Place(place.clone())),
                message: None,
                site: Some(span),
                span: invariant.span,
            });
        }
    }
}
