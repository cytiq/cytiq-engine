//! An instrument can export unmixed abundances, declared in `$PnTYPE`
//! (FCS 3.2), next to a spillover keyword and without any cytiq keyword.
//! Gating never compensates those channels: not through the file's own
//! matrix (`FCS`) and not through a matrix of the strategy.

use std::collections::HashMap;
use std::path::PathBuf;

use cytiq_fcs::{FcsDataset, FcsReader, FcsWriteOptions, FcsWriteParameter};
use cytiq_gating::{
    CompensationRef, Dimension, Gate, GateKind, GatingError, GatingStrategy, SpectrumMatrix,
};

/// `FL1-A` and `FL2-A` declared unmixed; the file's `$SPILL` covers only
/// `FL1-A`.
fn declared_unmixed(name: &str) -> FcsDataset {
    let directory = std::env::temp_dir().join(format!(
        "cytiq-gating-single-processing-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let path: PathBuf = directory.join("sample.fcs");
    cytiq_fcs::write_fcs3_1_exact_with_options(
        &path,
        &[
            FcsWriteParameter::new("FL1-A").with_keyword("TYPE", "Unmixed_Fluorescence"),
            FcsWriteParameter::new("FL2-A").with_keyword("TYPE", "Unmixed_Fluorescence"),
        ],
        &[vec![1.0, 2.0, 3.0], vec![1.0, 2.0, 3.0]],
        &FcsWriteOptions::new().with_text_keyword("$SPILL", "1,FL1-A,1"),
    )
    .unwrap();
    let dataset = FcsReader::open(&path).and_then(FcsReader::read).unwrap();
    std::fs::remove_dir_all(directory).ok();
    dataset
}

fn dimension(name: &str, compensation: CompensationRef) -> Dimension {
    Dimension {
        name: name.to_owned(),
        compensation,
        transform: None,
        min: Some(0.0),
        max: Some(10.0),
    }
}

fn strategy(dimension: &Dimension) -> GatingStrategy {
    let matrix = SpectrumMatrix {
        fluorochromes: vec!["FL1-A".to_owned()],
        detectors: vec!["FL1-A".to_owned()],
        values: vec![1.0],
    };
    GatingStrategy::new(
        vec![Gate {
            id: "g".to_owned(),
            parent_id: None,
            kind: GateKind::Rectangle {
                dimensions: vec![dimension.clone()],
            },
        }],
        HashMap::new(),
        HashMap::from([("m".to_owned(), matrix)]),
    )
    .unwrap()
}

fn assert_refused(result: Result<impl std::fmt::Debug, GatingError>) {
    match result {
        Err(GatingError::AlreadyProcessed {
            channel,
            action,
            state,
            ..
        }) => {
            assert_eq!((channel.as_str(), action), ("FL1-A", "compensate"));
            assert!(state.contains("$PnTYPE"), "{state}");
        }
        other => panic!("expected AlreadyProcessed, got {other:?}"),
    }
}

#[test]
fn fcs_compensation_of_a_declared_unmixed_channel_is_refused() {
    let dataset = declared_unmixed("fcs");
    let dimension = dimension("FL1-A", CompensationRef::Fcs);
    let strategy = strategy(&dimension);
    assert_refused(strategy.gate_sample(&dataset));
    // The path `cytiq clean` uses for its viability axis.
    assert_refused(strategy.dimension_values(&dataset, &dimension));
}

#[test]
fn strategy_matrix_on_a_declared_unmixed_channel_is_refused() {
    let dataset = declared_unmixed("matrix");
    let dimension = dimension("FL1-A", CompensationRef::Matrix("m".to_owned()));
    let strategy = strategy(&dimension);
    assert_refused(strategy.gate_sample(&dataset));
    assert_refused(strategy.dimension_values(&dataset, &dimension));
}

#[test]
fn declared_unmixed_channels_gate_when_nothing_compensates_them() {
    let dataset = declared_unmixed("allowed");
    for dimension in [
        dimension("FL1-A", CompensationRef::Uncompensated),
        // The file's matrix does not include `FL2-A`.
        dimension("FL2-A", CompensationRef::Fcs),
    ] {
        let strategy = strategy(&dimension);
        let results = strategy.gate_sample(&dataset).unwrap();
        assert_eq!(results.count("g"), Some(3), "{}", dimension.name);
        assert_eq!(
            strategy.dimension_values(&dataset, &dimension).unwrap(),
            [1.0, 2.0, 3.0]
        );
    }
}
