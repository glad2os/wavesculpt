//! Кривые LFO вместе с писательской стороной LUT аудио-потока.
//!
//! Хост восстанавливает состояние через `PersistentField::set` на главном
//! потоке. nice-plug, в отличие от nih-plug, после этого не вызывает
//! `activate()` повторно, поэтому LUT перестраивается прямо здесь: аудио-поток
//! получает загруженные кривые со следующего блока, даже если редактор закрыт.
//!
//! Аудио-поток сюда не обращается: он читает только `triple_buffer::Output`.
//!
//! **Поток `set()` (проверено по nice-plug 0.4.2).** Загрузка состояния хостом
//! идёт через `set_state_inner()` прямо в потоке вызова: CLAP
//! `ext_state_load` (`wrapper/clap/wrapper.rs`) и VST3 `IComponent::setState`
//! (`wrapper/vst3/wrapper.rs`) — оба главный поток хоста. На аудио-поток
//! nice-plug переносит загрузку только для `GuiContext::set_state` из
//! редактора во время обработки (`set_state_object_from_gui`, применяется в
//! конце `process()`); WaveSculpt её не вызывает. Поэтому блокировки и
//! запекание 9 × 2048 точек в `set()` аудио-поток не задерживают. Если
//! редактор когда-нибудь начнёт вызывать `set_state` (пресеты), запекание
//! нужно вынести из `set()`.

use std::ops::Deref;
use std::sync::{Mutex, RwLock};

use nice_plug::params::persist::PersistentField;

use crate::curve::{CurveBank, LfoTables};

#[derive(Default)]
pub struct CurveStore {
    bank: RwLock<CurveBank>,
    /// Подключается в `WaveSculpt::default()`; до этого публиковать некуда.
    lut_in: Mutex<Option<triple_buffer::Input<LfoTables>>>,
}

impl CurveStore {
    /// Создать тройной буфер из текущих кривых. Писательскую сторону хранит
    /// `CurveStore`, читательскую получает аудио-поток.
    pub fn connect(&self) -> triple_buffer::Output<LfoTables> {
        let tables = match self.bank.read() {
            Ok(bank) => LfoTables::from_bank(&bank),
            Err(_) => LfoTables::from_bank(&CurveBank::default()),
        };
        let (input, output) = triple_buffer::TripleBuffer::new(&tables).split();
        if let Ok(mut slot) = self.lut_in.lock() {
            *slot = Some(input);
        }
        output
    }

    /// «Запечь» кривые в LUT и отдать аудио-потоку (GUI и главный поток).
    pub fn publish(&self, bank: &CurveBank) {
        if let Ok(mut slot) = self.lut_in.lock() {
            if let Some(input) = slot.as_mut() {
                input.input_buffer_mut().bake_from(bank);
                input.publish();
            }
        }
    }

    /// Нормализовать сохранённые кривые и опубликовать их.
    pub fn republish(&self) {
        if let Ok(mut bank) = self.bank.write() {
            bank.normalize();
            self.publish(&bank);
        }
    }
}

/// GUI работает с кривыми как с `RwLock<CurveBank>`.
impl Deref for CurveStore {
    type Target = RwLock<CurveBank>;

    fn deref(&self) -> &Self::Target {
        &self.bank
    }
}

impl<'a> PersistentField<'a, CurveBank> for CurveStore {
    fn set(&self, mut new_value: CurveBank) {
        new_value.normalize();
        if let Ok(mut bank) = self.bank.write() {
            *bank = new_value;
            self.publish(&bank);
        }
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&CurveBank) -> R,
    {
        match self.bank.read() {
            Ok(bank) => f(&bank),
            Err(poisoned) => f(&poisoned.into_inner()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::{Curve, CurveNode};

    /// Загрузка состояния сразу меняет LUT аудио-потока, без `activate()`.
    #[test]
    fn restoring_state_republishes_the_lut() {
        let store = CurveStore::default();
        let mut out = store.connect();
        let before = out.read().tables[0];

        let mut bank = CurveBank::default();
        if let Some(c) = bank.curve_mut(0) {
            *c = Curve {
                nodes: vec![CurveNode::new(0.0, 0.25), CurveNode::new(1.0, 0.25)],
            };
        }
        let json = serde_json::to_string(&bank).expect("serialize");
        PersistentField::set(&store, serde_json::from_str(&json).expect("deserialize"));

        let after = out.read().tables[0];
        assert_ne!(before, after);
        assert!(after.iter().all(|v| (v - 0.25).abs() < 1e-4));
        // И сериализация отдаёт то, что загрузили.
        let back = store.map(|b| serde_json::to_string(b).expect("serialize"));
        assert_eq!(back, json);
    }
}
