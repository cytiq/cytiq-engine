#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cytiq_fcs::{
    ColumnData, FcsDataset, FcsReader, FcsWriteParameter, MARGINS_KEYWORD, Parameter, SignalState,
    UNMIXING_KEYWORD, UnmixingState,
};
use cytiq_mask::EventMask;
use cytiq_publish::{Existing, Prepared};
use log::{debug, info, warn};
use nalgebra::{DMatrix, DVector};
use rayon::prelude::*;
use serde::Serialize;

use crate::error::AutoSpectralError;
use crate::export::stage_outputs;
use crate::manifest::{
    ControlManifestRow, DetectorSpec, SampleManifestRow, is_autofluorescence_dye,
    normalize_identifier,
};
use crate::spectrum;

pub const SOLVER: &str = "ols";
/// How the OLS solution is computed: a Householder QR solve, which avoids the
/// squared condition number of the normal equations `(AᵀA)⁻¹Aᵀ`.
pub const SOLVER_METHOD: &str = "householder_qr";
pub const AF_COMPONENT_COUNT: usize = 1;
pub const DEFAULT_FSC_CHANNEL: &str = "FSC-A";
pub const DEFAULT_SSC_CHANNEL: &str = "SSC-A";
pub const SCATTER_GATE_LOWER_QUANTILE: f64 = 0.01;
pub const SCATTER_GATE_UPPER_QUANTILE: f64 = 0.99;
/// `asp$positivity.threshold`: positives lie above this quantile of the
/// negative (autofluorescence) control's primary channel.
pub const POSITIVITY_THRESHOLD: f64 = 0.99;
/// `asp$positive.n`: the brightest positives used for each spectrum.
pub const POSITIVE_EVENT_LIMIT: usize = 500;
/// `asp$negative.n`: scatter-matched negatives used for each spectrum.
pub const NEGATIVE_EVENT_LIMIT: usize = 1_000;
pub const MIN_RETAINED_EVENTS: usize = 20;
/// `asp$min.cell.stop.n`.
pub const MIN_POSITIVE_EVENTS: usize = 20;
pub const CONDITION_NUMBER_LIMIT: f64 = 1.0e8;
/// The AF spectrum is reported unstable when re-estimating it on the
/// runner-up AF detector moves it below this cosine: the minimum
/// `autospectral.spectra.*.cosine` of `parity/tolerances.json`, so a near-tied
/// peak changes the reference more than implementations may differ.
pub const AF_PEAK_COSINE_THRESHOLD: f64 = 0.9999;
/// Never inferred as detectors: acquisition time and the event lineage.
pub const AUTO_EXCLUDED_CHANNELS: &[&str] = &["Time", cytiq_fcs::ORIGINAL_ID_PARAMETER];

const SPECTRUM_EPSILON: f64 = 1e-12;
const UNMIX_EVENT_CHUNK_SIZE: usize = 8_192;

#[derive(Clone, Debug, PartialEq)]
pub struct AutoSpectralConfig {
    pub fsc: String,
    pub ssc: String,
    pub detectors: Vec<DetectorSpec>,
    pub output_dir: PathBuf,
    pub debug_dir: Option<PathBuf>,
    /// Clean controls before building spectra (the default): drop events on
    /// raw detector margins and gate FSC/SSC with the `AutoSpill` KDE gate.
    /// `false` keeps the 1-99% quantile box, for controls too small for the
    /// KDE gate; on real cell controls it keeps debris and saturated events
    /// that bias the spectra.
    pub clean_controls: bool,
    /// Publish into an `output_dir` that already holds files, replacing them;
    /// otherwise a non-empty `output_dir` is refused before any input is read.
    pub overwrite: bool,
}

/// Control gate names recorded in `run.json`.
const CONTROL_GATE_QUANTILE: &str = "fsc_ssc_quantile_box";
const CONTROL_GATE_CLEAN: &str = "detector_margins+autospill_kde_gate";

fn control_gate(config: &AutoSpectralConfig) -> &'static str {
    if config.clean_controls {
        CONTROL_GATE_CLEAN
    } else {
        CONTROL_GATE_QUANTILE
    }
}

impl AutoSpectralConfig {
    #[must_use]
    pub fn new(output_dir: PathBuf) -> Self {
        Self {
            fsc: DEFAULT_FSC_CHANNEL.to_owned(),
            ssc: DEFAULT_SSC_CHANNEL.to_owned(),
            detectors: Vec::new(),
            output_dir,
            debug_dir: None,
            clean_controls: true,
            overwrite: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AutoSpectralSummary {
    pub run_id: String,
    pub solver: String,
    pub solver_method: String,
    /// How control events were selected before building spectra.
    pub control_gate: String,
    pub spectral_channels: Vec<String>,
    pub components: Vec<String>,
    pub condition_number: f64,
    pub reference_diagnostics: ReferenceDiagnostics,
    pub controls: Vec<ControlQc>,
    pub samples: Vec<SampleQc>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ControlQc {
    pub dye: String,
    pub filename: String,
    pub primary_channel: Option<String>,
    pub total_events: usize,
    pub retained_events: usize,
    pub positive_events: Option<usize>,
    /// Events of the autofluorescence control matched to the positives on
    /// scatter, the spectrum's negatives.
    pub negative_events: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SampleQc {
    pub filename: String,
    pub events_processed: usize,
    pub residual_mean: f64,
    pub residual_median: f64,
    pub residual_p95: f64,
    pub negative_fraction: f64,
    /// RMS in each raw detector's units, in `spectral_channels` order.
    pub detector_residual_rms: Vec<f64>,
    /// sqrt(sum(residual²) / sum(raw detector signal²)); absent for zero signal.
    pub relative_residual_rms: Option<f64>,
    pub component_negative_fraction: Vec<f64>,
    pub output_path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ReferenceDiagnostics {
    pub af_peak_detector: String,
    pub af_detector_means: Vec<f64>,
    pub singular_values: Vec<f64>,
    pub fluorophore_condition_number: f64,
    pub spectral_cosine: Vec<Vec<f64>>,
    /// P Pᵀ for independent unit-variance detector noise. This is a model
    /// sensitivity, not empirical spreading or a fitted photon-noise model.
    pub unit_noise_covariance: Vec<Vec<f64>>,
    /// How the AF spectrum depends on the detector it is regressed on;
    /// absent with a single detector.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub af_peak_sensitivity: Option<AfPeakSensitivity>,
}

/// The AF spectrum re-estimated on the detector with the second-highest gated
/// mean, from the same events. A single AF source gives the same normalised
/// spectrum on either detector; a lower cosine means the near-tied argmax
/// choice moves the reference (for example, more than one AF source).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AfPeakSensitivity {
    pub runner_up_detector: String,
    /// (peak mean − runner-up mean) / |peak mean|; absent for a zero peak mean.
    pub relative_margin: Option<f64>,
    /// Cosine between the spectra estimated on the peak and the runner-up;
    /// absent when no spectrum can be estimated on the runner-up.
    pub runner_up_spectrum_cosine: Option<f64>,
    pub cosine_threshold: f64,
    /// `runner_up_spectrum_cosine >= cosine_threshold`; absent with it.
    pub stable: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SpectralReferenceSet {
    pub detectors: Vec<String>,
    pub components: Vec<SpectralComponent>,
    pub condition_number: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SpectralComponent {
    pub name: String,
    pub kind: ComponentKind,
    pub spectrum: Vec<f64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentKind {
    Fluorophore,
    Autofluorescence,
}

#[derive(Clone, Debug)]
pub struct AutoSpectralResult {
    pub references: SpectralReferenceSet,
    pub samples: Vec<UnmixedSample>,
    pub summary: AutoSpectralSummary,
    /// The events behind every reference spectrum; only with `debug_dir`.
    pub reference_events: Option<ReferenceEvents>,
}

/// Version of `<debug-dir>/reference_events.json`.
pub const REFERENCE_EVENTS_SCHEMA_VERSION: u32 = 1;

/// The events every reference spectrum was fitted on, written to
/// `<debug-dir>/reference_events.json` so an independent implementation can
/// refit the spectra exactly (`parity/scientific/af_estimators.py`). Rows are
/// zero-based FCS DATA rows in the order the estimator read them; detector
/// indices refer to `detectors`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ReferenceEvents {
    pub schema_version: u32,
    pub detectors: Vec<String>,
    pub control_gate: String,
    pub autofluorescence: AutofluorescenceEvents,
    pub single_stains: Vec<SingleStainEvents>,
}

/// The gated events of the autofluorescence control: the AF spectrum's
/// events and the pool every single stain draws its negatives from.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AutofluorescenceEvents {
    pub filename: String,
    pub dye: String,
    pub total_events: usize,
    /// First detector of the highest gated mean (R `which.max`).
    pub peak_detector: usize,
    /// First detector of the highest gated mean apart from the peak; absent
    /// with a single detector.
    pub runner_up_detector: Option<usize>,
    /// Ascending.
    pub retained: Vec<usize>,
}

/// One single-stain control's events: positives from its own `retained`
/// rows, negatives from the autofluorescence control's `retained` rows.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SingleStainEvents {
    pub filename: String,
    pub dye: String,
    pub primary_detector: usize,
    pub total_events: usize,
    /// Ascending.
    pub retained: Vec<usize>,
    /// Ascending.
    pub positive: Vec<usize>,
    /// Rows of the autofluorescence control, in the order they were matched.
    pub matched_negative: Vec<usize>,
}

#[derive(Clone, Debug)]
pub struct UnmixedSample {
    pub output_path: PathBuf,
    pub parameters: Vec<FcsWriteParameter>,
    /// Passed-through columns hold their exact source values; unmixed
    /// components are rounded to f32.
    pub columns: Vec<Vec<f64>>,
    pub text_keywords: Vec<(String, String)>,
    /// Raw detector-margin flags per event (`margin_pass`), written next to
    /// the unmixed FCS.
    pub mask: EventMask,
}

pub struct AutoSpectralRunner;

#[derive(Clone, Debug)]
struct LoadedControl {
    row: ControlManifestRow,
    path: PathBuf,
    dataset: FcsDataset,
    primary_channel: Option<String>,
    is_autofluorescence: bool,
}

#[derive(Clone, Debug)]
struct LoadedSample {
    row: SampleManifestRow,
    path: PathBuf,
    dataset: FcsDataset,
}

#[derive(Clone, Debug)]
struct BuiltReferences {
    set: SpectralReferenceSet,
    matrix: DMatrix<f64>,
    unmixing: DMatrix<f64>,
    controls: Vec<ControlQc>,
    diagnostics: ReferenceDiagnostics,
    events: Option<ReferenceEvents>,
}

#[derive(Clone, Debug)]
struct BuiltControlReference {
    component: SpectralComponent,
    control_qc: ControlQc,
    events: Option<SingleStainEvents>,
}

#[derive(Clone, Debug)]
struct UnmixedChunk {
    component_columns: Vec<Vec<f32>>,
    residuals: Vec<f64>,
    negative_count: usize,
    residual_squares: Vec<f64>,
    signal_squares: Vec<f64>,
    component_negatives: Vec<usize>,
}

impl AutoSpectralRunner {
    /// The control and sample files `run` reads: each row's file under
    /// `input_dir`, in manifest order.
    #[must_use]
    pub fn input_files(
        controls: &[crate::manifest::ControlManifestRow],
        samples: &[crate::manifest::SampleManifestRow],
        input_dir: &Path,
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        (
            controls
                .iter()
                .map(|row| input_dir.join(&row.filename))
                .collect(),
            samples
                .iter()
                .map(|row| input_dir.join(&row.filename))
                .collect(),
        )
    }

    /// [`Self::prepare`], then publish, without a provenance record.
    ///
    /// # Errors
    ///
    /// As [`Self::prepare`], and what publishing returns.
    pub fn run(
        controls: &[ControlManifestRow],
        samples: &[SampleManifestRow],
        input_dir: impl AsRef<Path>,
        config: &AutoSpectralConfig,
    ) -> Result<AutoSpectralSummary, AutoSpectralError> {
        Ok(Self::prepare(controls, samples, input_dir, config)?.commit()?)
    }

    /// Run the `AutoSpectral` MVP pipeline and stage all configured outputs.
    /// Nothing is published.
    ///
    /// # Errors
    ///
    /// Returns an error if FCS files cannot be loaded, references cannot be
    /// built, samples cannot be unmixed, or outputs cannot be staged.
    pub fn prepare(
        controls: &[ControlManifestRow],
        samples: &[SampleManifestRow],
        input_dir: impl AsRef<Path>,
        config: &AutoSpectralConfig,
    ) -> Result<Prepared<AutoSpectralSummary>, AutoSpectralError> {
        Self::prepare_inner(controls, samples, input_dir.as_ref(), config)
    }

    fn prepare_inner(
        controls: &[ControlManifestRow],
        samples: &[SampleManifestRow],
        input_dir: &Path,
        config: &AutoSpectralConfig,
    ) -> Result<Prepared<AutoSpectralSummary>, AutoSpectralError> {
        let existing = Existing::overwrite(config.overwrite);
        cytiq_publish::check_output_dir(&config.output_dir, existing)?;
        info!(
            "autospectral pipeline: loading {} controls and {} samples from {}",
            controls.len(),
            samples.len(),
            input_dir.display()
        );
        let loaded_controls = load_controls(controls, input_dir)?;
        let sample_headers = load_samples(samples, input_dir, true)?;
        let detectors = resolve_detectors(&loaded_controls, &sample_headers, config)?;
        info!(
            "autospectral pipeline: using {} spectral detectors",
            detectors.len()
        );
        let references = build_references(&loaded_controls, &detectors, config)?;
        // Spectra own their values; release full control acquisitions before
        // allocating sample detector matrices and unmixed columns.
        drop(loaded_controls);
        let loaded_samples = load_samples(samples, input_dir, false)?;
        let output_paths = sample_output_paths(samples, &config.output_dir);
        let unmixed_samples = unmix_samples(
            &loaded_samples,
            &detectors,
            &references.set.components,
            &references.matrix,
            &references.unmixing,
            &output_paths,
        )?;
        let sample_qc = unmixed_samples
            .iter()
            .map(|sample| sample.summary.clone())
            .collect::<Vec<_>>();
        let summary = AutoSpectralSummary {
            run_id: run_id(),
            solver: SOLVER.to_owned(),
            solver_method: SOLVER_METHOD.to_owned(),
            control_gate: control_gate(config).to_owned(),
            spectral_channels: detectors,
            components: references
                .set
                .components
                .iter()
                .map(|component| component.name.clone())
                .collect(),
            condition_number: references.set.condition_number,
            reference_diagnostics: references.diagnostics,
            controls: references.controls,
            samples: sample_qc,
        };
        ensure_finite_diagnostics(&summary)?;
        let result = AutoSpectralResult {
            references: references.set,
            samples: unmixed_samples
                .into_iter()
                .map(|sample| UnmixedSample {
                    output_path: sample.summary.output_path,
                    parameters: sample.parameters,
                    columns: sample.columns,
                    text_keywords: sample.text_keywords,
                    mask: sample.mask,
                })
                .collect(),
            summary,
            reference_events: references.events,
        };
        let publication = stage_outputs(
            &result,
            &config.output_dir,
            existing,
            config.debug_dir.as_deref(),
        )?;
        info!("autospectral pipeline: completed successfully");
        Ok(Prepared {
            summary: result.summary,
            publication,
        })
    }
}

#[derive(Clone, Debug)]
struct WorkingUnmixedSample {
    parameters: Vec<FcsWriteParameter>,
    columns: Vec<Vec<f64>>,
    text_keywords: Vec<(String, String)>,
    mask: EventMask,
    summary: SampleQc,
}

fn load_controls(
    rows: &[ControlManifestRow],
    input_dir: &Path,
) -> Result<Vec<LoadedControl>, AutoSpectralError> {
    parallel_try_map(rows, "control loading", |_, row| {
        let path = input_dir.join(&row.filename);
        let dataset = load_dataset(&path)?;
        let is_autofluorescence = is_autofluorescence_dye(&row.dye);
        let primary_channel = if is_autofluorescence {
            None
        } else if let Some(primary_channel) = row.primary_channel.as_deref() {
            Some(primary_channel.trim().to_owned())
        } else {
            Some(infer_primary_channel(&row.dye, &path, &dataset.parameters)?)
        };
        Ok(LoadedControl {
            row: row.clone(),
            path,
            dataset,
            primary_channel,
            is_autofluorescence,
        })
    })
}

fn load_samples(
    rows: &[SampleManifestRow],
    input_dir: &Path,
    metadata_only: bool,
) -> Result<Vec<LoadedSample>, AutoSpectralError> {
    parallel_try_map(rows, "sample loading", |_, row| {
        let path = input_dir.join(&row.filename);
        let dataset = if metadata_only {
            load_sample_metadata(&path)?
        } else {
            load_dataset(&path)?
        };
        Ok(LoadedSample {
            row: row.clone(),
            path,
            dataset,
        })
    })
}

fn load_sample_metadata(path: &Path) -> Result<FcsDataset, AutoSpectralError> {
    if !path.is_file() {
        return Err(AutoSpectralError::MissingFcsFile { path: path.into() });
    }
    let stream = FcsReader::open(path)
        .and_then(|reader| {
            reader.stream(
                std::num::NonZeroUsize::MIN,
                cytiq_fcs::FcsReadLimits::default(),
            )
        })
        .map_err(|source| AutoSpectralError::FcsRead {
            path: path.into(),
            source,
        })?;
    if stream.metadata.event_count == 0 {
        return Err(AutoSpectralError::EmptyFcs { path: path.into() });
    }
    let data = stream.batches.empty_batch();
    let metadata = stream.metadata;
    let dataset = FcsDataset {
        version: metadata.version,
        header: metadata.header,
        text: metadata.text,
        parameters: metadata.parameters,
        data,
        analysis: None,
    };
    cytiq_fcs::ensure_linear_scale(&dataset).map_err(|source| AutoSpectralError::FcsRead {
        path: path.into(),
        source,
    })?;
    ensure_raw_acquisition(path, &dataset)?;
    Ok(dataset)
}

fn load_dataset(path: &Path) -> Result<FcsDataset, AutoSpectralError> {
    if !path.is_file() {
        return Err(AutoSpectralError::MissingFcsFile {
            path: path.to_path_buf(),
        });
    }
    debug!("loading FCS file {}", path.display());
    let dataset = FcsReader::open(path)
        .and_then(FcsReader::read)
        .and_then(|dataset| cytiq_fcs::ensure_linear_scale(&dataset).map(|()| dataset))
        .map_err(|source| AutoSpectralError::FcsRead {
            path: path.to_path_buf(),
            source,
        })?;
    if dataset.event_count() == 0 {
        return Err(AutoSpectralError::EmptyFcs {
            path: path.to_path_buf(),
        });
    }
    ensure_raw_acquisition(path, &dataset)?;
    Ok(dataset)
}

/// Unmixing fits raw detector values, and the output keeps no earlier
/// `CYTIQ_*` state, so a processed file would lose its history silently. A
/// file whose `$PnTYPE` declares unmixed fluorescence (as another unmixer
/// writes it) holds abundances, not detectors: refused even without a cytiq
/// keyword, since its components would otherwise be unmixed again as if they
/// were detectors.
fn ensure_raw_acquisition(path: &Path, dataset: &FcsDataset) -> Result<(), AutoSpectralError> {
    let state = SignalState::of(&dataset.text).map_err(|source| AutoSpectralError::FcsRead {
        path: path.to_path_buf(),
        source,
    })?;
    if !state.is_raw() {
        return Err(AutoSpectralError::ProcessedInput {
            path: path.to_path_buf(),
            state: state.to_string(),
        });
    }
    let components = cytiq_fcs::DeclaredTypes::of(&dataset.parameters).unmixed;
    if !components.is_empty() {
        return Err(AutoSpectralError::UnmixedInput {
            path: path.to_path_buf(),
            components,
        });
    }
    Ok(())
}

fn resolve_detectors(
    controls: &[LoadedControl],
    samples: &[LoadedSample],
    config: &AutoSpectralConfig,
) -> Result<Vec<String>, AutoSpectralError> {
    let detectors = if config.detectors.is_empty() {
        infer_detectors(controls, samples, config)?
    } else {
        config
            .detectors
            .iter()
            .map(|detector| detector.channel.clone())
            .collect::<Vec<_>>()
    };
    if let Some(channel) = detectors
        .iter()
        .find(|channel| channel.as_str() == cytiq_fcs::ORIGINAL_ID_PARAMETER)
    {
        return Err(AutoSpectralError::ReservedDetectorChannel {
            value: channel.clone(),
        });
    }

    if detectors.is_empty() {
        return Err(AutoSpectralError::DetectorInferenceFailed);
    }
    for control in controls {
        validate_detector_presence(&control.path, &control.dataset, &detectors)?;
    }
    for sample in samples {
        validate_detector_presence(&sample.path, &sample.dataset, &detectors)?;
    }

    Ok(detectors)
}

fn infer_detectors(
    controls: &[LoadedControl],
    samples: &[LoadedSample],
    config: &AutoSpectralConfig,
) -> Result<Vec<String>, AutoSpectralError> {
    let Some(first) = controls.first() else {
        return Err(AutoSpectralError::DetectorInferenceFailed);
    };
    let all_datasets = controls
        .iter()
        .map(|control| (&control.path, &control.dataset))
        .chain(samples.iter().map(|sample| (&sample.path, &sample.dataset)))
        .collect::<Vec<_>>();
    let detectors = first
        .dataset
        .parameters
        .iter()
        .filter(|parameter| !is_auto_excluded_channel(&parameter.name, config))
        .filter(|parameter| {
            all_datasets.iter().all(|(_, dataset)| {
                find_parameter_index(&dataset.parameters, &parameter.name).is_some()
            })
        })
        .map(|parameter| parameter.name.clone())
        .collect::<Vec<_>>();

    if detectors.is_empty() {
        return Err(AutoSpectralError::DetectorInferenceFailed);
    }

    Ok(detectors)
}

fn validate_detector_presence(
    path: &Path,
    dataset: &FcsDataset,
    detectors: &[String],
) -> Result<(), AutoSpectralError> {
    for detector in detectors {
        if find_parameter_index(&dataset.parameters, detector).is_none() {
            return Err(AutoSpectralError::MissingDetectorChannel {
                path: path.to_path_buf(),
                channel: detector.clone(),
            });
        }
    }

    Ok(())
}

fn build_references(
    controls: &[LoadedControl],
    detectors: &[String],
    config: &AutoSpectralConfig,
) -> Result<BuiltReferences, AutoSpectralError> {
    let component_count = controls.len();
    if detectors.len() < component_count {
        return Err(AutoSpectralError::TooFewDetectors {
            detectors: detectors.len(),
            components: component_count,
        });
    }

    let autofluorescence = controls
        .iter()
        .find(|control| control.is_autofluorescence)
        .ok_or(AutoSpectralError::MissingAutofluorescenceControl)?;
    let af = build_af_reference(autofluorescence, detectors, config)?;
    let keep_events = config.debug_dir.is_some();
    let negatives = Negatives {
        columns: &af.columns,
        events: &af.gate,
        scatter: scatter_points(
            &autofluorescence.path,
            &autofluorescence.dataset,
            &af.gate,
            config,
        )?,
    };

    let single_stain_controls = controls
        .iter()
        .filter(|control| !control.is_autofluorescence)
        .collect::<Vec<_>>();
    let built_single_stains = parallel_try_map(
        &single_stain_controls,
        "single-stain reference spectra",
        |_, control| {
            build_single_stain_reference(control, detectors, config, &negatives, keep_events)
        },
    )?;
    drop(negatives);
    let mut components = Vec::with_capacity(component_count);
    let mut controls_qc = Vec::with_capacity(component_count);
    let mut single_stain_events = Vec::with_capacity(built_single_stains.len());
    for reference in built_single_stains {
        components.push(reference.component);
        controls_qc.push(reference.control_qc);
        single_stain_events.extend(reference.events);
    }
    controls_qc.push(ControlQc {
        dye: autofluorescence.row.dye.clone(),
        filename: autofluorescence.row.filename.clone(),
        primary_channel: None,
        total_events: autofluorescence.dataset.event_count(),
        retained_events: af.gate.len(),
        positive_events: None,
        negative_events: None,
    });
    let events = keep_events.then(|| ReferenceEvents {
        schema_version: REFERENCE_EVENTS_SCHEMA_VERSION,
        detectors: detectors.to_vec(),
        control_gate: control_gate(config).to_owned(),
        autofluorescence: AutofluorescenceEvents {
            filename: autofluorescence.row.filename.clone(),
            dye: autofluorescence.row.dye.clone(),
            total_events: autofluorescence.dataset.event_count(),
            peak_detector: af.peak,
            runner_up_detector: af.runner_up,
            retained: af.gate,
        },
        single_stains: single_stain_events,
    });
    components.push(SpectralComponent {
        name: "Autofluorescence".to_owned(),
        kind: ComponentKind::Autofluorescence,
        spectrum: af.spectrum,
    });

    // calculate.condition.number: fluorophores only, warn when kappa > n.
    let fluorophore_count = components.len() - AF_COMPONENT_COUNT;
    let matrix = reference_matrix(detectors.len(), &components);
    let (fluorophore_condition, condition_number) =
        spectral_conditioning(&matrix, fluorophore_count)?;
    let unmixing = unmixing_matrix(&matrix)?;

    Ok(BuiltReferences {
        diagnostics: reference_diagnostics(
            &matrix,
            &unmixing,
            detectors[af.peak].clone(),
            af.means,
            fluorophore_condition,
            af.sensitivity,
        ),
        set: SpectralReferenceSet {
            detectors: detectors.to_vec(),
            components,
            condition_number,
        },
        matrix,
        unmixing,
        controls: controls_qc,
        events,
    })
}

/// The autofluorescence reference: the control's gated events and the
/// spectrum fitted on them.
struct AfReference {
    columns: Vec<Vec<f64>>,
    gate: Vec<usize>,
    means: Vec<f64>,
    peak: usize,
    runner_up: Option<usize>,
    spectrum: Vec<f64>,
    sensitivity: Option<AfPeakSensitivity>,
}

fn build_af_reference(
    control: &LoadedControl,
    detectors: &[String],
    config: &AutoSpectralConfig,
) -> Result<AfReference, AutoSpectralError> {
    let columns = detector_columns(&control.path, &control.dataset, detectors)?;
    let gate = retained_indices(&control.path, &control.dataset, detectors, &columns, config)?;
    // The AF component is a spectrum like the others, on the detector with
    // the highest mean (`define.flow.control`'s `which.max`: the first one).
    let means = mean_spectrum(&columns, &gate);
    let peak = first_maximum(&means, None).unwrap_or(0);
    let runner_up = first_maximum(&means, Some(peak));
    let spectrum = estimate_spectrum(&control.path, &[(&columns, &gate)], peak)?;
    let sensitivity = runner_up.map(|runner_up| {
        af_peak_sensitivity(
            &control.path,
            (&columns, &gate),
            &means,
            (peak, runner_up),
            detectors,
            &spectrum,
        )
    });
    Ok(AfReference {
        columns,
        gate,
        means,
        peak,
        runner_up,
        spectrum,
        sensitivity,
    })
}

fn spectral_conditioning(
    matrix: &DMatrix<f64>,
    fluorophore_count: usize,
) -> Result<(f64, f64), AutoSpectralError> {
    let fluorophore_condition =
        condition_number(&matrix.columns(0, fluorophore_count).into_owned())?;
    let condition_number = condition_number(matrix)?;
    if fluorophore_condition > fluorophore_count as f64 {
        warn!(
            "fluorophore mixing matrix condition number {fluorophore_condition:.2} exceeds the number of fluorophores ({fluorophore_count})"
        );
    }
    if condition_number > CONDITION_NUMBER_LIMIT {
        return Err(AutoSpectralError::IllConditionedReferenceMatrix {
            condition: condition_number,
            limit: CONDITION_NUMBER_LIMIT,
        });
    }
    Ok((fluorophore_condition, condition_number))
}

/// The autofluorescence control's gated events, which every single stain
/// draws its negatives from.
struct Negatives<'a> {
    columns: &'a [Vec<f64>],
    events: &'a [usize],
    /// FSC/SSC of `events`, in the same order.
    scatter: Vec<[f64; 2]>,
}

fn build_single_stain_reference(
    control: &LoadedControl,
    detectors: &[String],
    config: &AutoSpectralConfig,
    negatives: &Negatives<'_>,
    keep_events: bool,
) -> Result<BuiltControlReference, AutoSpectralError> {
    let primary_channel = control
        .primary_channel
        .as_deref()
        .expect("single-stain controls have primary channels");
    let primary_detector_index = detectors
        .iter()
        .position(|channel| channel == primary_channel)
        .ok_or_else(|| AutoSpectralError::DetectorMismatch {
            path: control.path.clone(),
            channel: primary_channel.to_owned(),
        })?;
    let columns = detector_columns(&control.path, &control.dataset, detectors)?;
    let retained = retained_indices(&control.path, &control.dataset, detectors, &columns, config)?;
    let negative_primary = negatives
        .events
        .iter()
        .map(|&index| negatives.columns[primary_detector_index][index])
        .collect::<Vec<_>>();
    let positive = positive_indices(
        &control.path,
        &columns,
        &retained,
        primary_detector_index,
        negative_primary,
    )?;
    // `clean.controls`: negatives are the autofluorescence events nearest the
    // positives on FSC/SSC, so the spectrum is not biased by the scatter (and
    // autofluorescence) of a different cell mix.
    let positive_scatter = scatter_points(&control.path, &control.dataset, &positive, config)?;
    let matched = spectrum::scatter_neighbours(&positive_scatter, &negatives.scatter)
        .into_iter()
        .map(|position| negatives.events[position])
        .collect::<Vec<_>>();
    let matched = spectrum::evenly_spaced(&matched, NEGATIVE_EVENT_LIMIT);
    let spectrum = estimate_spectrum(
        &control.path,
        &[(&columns, &positive), (negatives.columns, &matched)],
        primary_detector_index,
    )?;

    let control_qc = ControlQc {
        dye: control.row.dye.clone(),
        filename: control.row.filename.clone(),
        primary_channel: Some(primary_channel.to_owned()),
        total_events: control.dataset.event_count(),
        retained_events: retained.len(),
        positive_events: Some(positive.len()),
        negative_events: Some(matched.len()),
    };
    let events = keep_events.then(|| SingleStainEvents {
        filename: control.row.filename.clone(),
        dye: control.row.dye.clone(),
        primary_detector: primary_detector_index,
        total_events: control.dataset.event_count(),
        retained,
        positive,
        matched_negative: matched,
    });

    Ok(BuiltControlReference {
        component: SpectralComponent {
            name: control.row.dye.clone(),
            kind: ComponentKind::Fluorophore,
            spectrum,
        },
        control_qc,
        events,
    })
}

fn retained_indices(
    path: &Path,
    dataset: &FcsDataset,
    detectors: &[String],
    detector_columns: &[Vec<f64>],
    config: &AutoSpectralConfig,
) -> Result<Vec<usize>, AutoSpectralError> {
    let fsc = channel_column(path, dataset, &config.fsc)?;
    let ssc = channel_column(path, dataset, &config.ssc)?;
    let mut valid = (0..dataset.event_count())
        .filter(|&index| {
            fsc[index].is_finite()
                && ssc[index].is_finite()
                && detector_columns
                    .iter()
                    .all(|column| column[index].is_finite())
        })
        .collect::<Vec<_>>();
    let retained = if config.clean_controls {
        clean_control_indices(path, dataset, detectors, &fsc, &ssc, valid, config)?
    } else {
        let fsc_values = valid.iter().map(|&index| fsc[index]).collect::<Vec<_>>();
        let ssc_values = valid.iter().map(|&index| ssc[index]).collect::<Vec<_>>();
        let fsc_low = quantile(fsc_values.clone(), SCATTER_GATE_LOWER_QUANTILE);
        let fsc_high = quantile(fsc_values, SCATTER_GATE_UPPER_QUANTILE);
        let ssc_low = quantile(ssc_values.clone(), SCATTER_GATE_LOWER_QUANTILE);
        let ssc_high = quantile(ssc_values, SCATTER_GATE_UPPER_QUANTILE);
        valid.retain(|&index| {
            (fsc_low..=fsc_high).contains(&fsc[index]) && (ssc_low..=ssc_high).contains(&ssc[index])
        });
        valid
    };
    if retained.len() < MIN_RETAINED_EVENTS {
        return Err(AutoSpectralError::TooFewRetainedEvents {
            path: path.to_path_buf(),
            retained: retained.len(),
            minimum: MIN_RETAINED_EVENTS,
        });
    }

    Ok(retained)
}

/// `--clean-controls`: drop events on a raw detector margin, then keep the
/// dense FSC/SSC core found by the `AutoSpill` KDE gate.
fn clean_control_indices(
    path: &Path,
    dataset: &FcsDataset,
    detectors: &[String],
    fsc: &[f64],
    ssc: &[f64],
    mut valid: Vec<usize>,
    config: &AutoSpectralConfig,
) -> Result<Vec<usize>, AutoSpectralError> {
    let detector_indices = detectors
        .iter()
        .filter_map(|detector| dataset.find_parameter(detector))
        .collect::<Vec<_>>();
    let margin_pass = cytiq_fcs::raw_margin_pass(dataset, &detector_indices).map_err(|source| {
        AutoSpectralError::FcsRead {
            path: path.to_path_buf(),
            source,
        }
    })?;
    valid.retain(|&index| margin_pass[index]);
    let points = valid
        .iter()
        .map(|&index| [fsc[index], ssc[index]])
        .collect::<Vec<_>>();
    // AutoSpill clamps scatter to the FSC range of the file.
    let data_max = find_parameter_index(&dataset.parameters, &config.fsc).and_then(|index| {
        let parameter = &dataset.parameters[index];
        let key = format!("$P{}R", parameter.index);
        parameter
            .keywords
            .iter()
            .find_map(|(candidate, value)| (*candidate == key).then_some(value))
            .and_then(|value| value.trim().parse::<f64>().ok())
    });
    let gate = cytiq_density::gate_events(&points, data_max).map_err(|reason| {
        AutoSpectralError::DegenerateScatterGate {
            path: path.to_path_buf(),
            reason,
        }
    })?;
    Ok(gate
        .gated_indices
        .into_iter()
        .map(|position| valid[position])
        .collect())
}

/// `get.universal.negative`: events above the 99th percentile of the negative
/// control's primary channel, keeping the brightest `positive.n` (500).
fn positive_indices(
    path: &Path,
    detector_columns: &[Vec<f64>],
    retained: &[usize],
    primary_detector_index: usize,
    negative_primary_values: Vec<f64>,
) -> Result<Vec<usize>, AutoSpectralError> {
    let primary = &detector_columns[primary_detector_index];
    let threshold = quantile(negative_primary_values, POSITIVITY_THRESHOLD);
    let mut positive = retained
        .iter()
        .copied()
        .filter(|&index| primary[index] > threshold)
        .collect::<Vec<_>>();
    positive.sort_by(|left, right| primary[*right].total_cmp(&primary[*left]));
    positive.truncate(POSITIVE_EVENT_LIMIT);
    positive.sort_unstable();
    if positive.len() < MIN_POSITIVE_EVENTS {
        return Err(AutoSpectralError::TooFewPositiveEvents {
            path: path.to_path_buf(),
            positive: positive.len(),
            minimum: MIN_POSITIVE_EVENTS,
        });
    }

    Ok(positive)
}

fn unmix_samples(
    samples: &[LoadedSample],
    detectors: &[String],
    components: &[SpectralComponent],
    reference_matrix: &DMatrix<f64>,
    unmixing: &DMatrix<f64>,
    output_paths: &[PathBuf],
) -> Result<Vec<WorkingUnmixedSample>, AutoSpectralError> {
    parallel_try_map(samples, "sample unmixing", |index, sample| {
        unmix_sample(
            sample,
            detectors,
            components,
            reference_matrix,
            unmixing,
            &output_paths[index],
        )
    })
}

fn sample_detector_columns<'a>(
    sample: &'a LoadedSample,
    detectors: &[String],
) -> Result<Vec<&'a ColumnData>, AutoSpectralError> {
    let detector_columns = detectors
        .iter()
        .map(|detector| {
            let index = sample.dataset.find_parameter(detector).ok_or_else(|| {
                AutoSpectralError::MissingChannel {
                    path: sample.path.clone(),
                    channel: detector.clone(),
                }
            })?;
            Ok(sample
                .dataset
                .data
                .column(index)
                .expect("resolved parameter has a data column"))
        })
        .collect::<Result<Vec<_>, AutoSpectralError>>()?;
    if detector_columns.iter().any(|column| match column {
        ColumnData::UInt(_) => false,
        ColumnData::F32(values) => values.iter().any(|v| !v.is_finite()),
        ColumnData::F64(values) => values.iter().any(|v| !v.is_finite()),
    }) {
        return Err(AutoSpectralError::NonFiniteSampleValues {
            path: sample.path.clone(),
        });
    }

    Ok(detector_columns)
}

fn unmix_sample(
    sample: &LoadedSample,
    detectors: &[String],
    components: &[SpectralComponent],
    reference_matrix: &DMatrix<f64>,
    unmixing: &DMatrix<f64>,
    output_path: &Path,
) -> Result<WorkingUnmixedSample, AutoSpectralError> {
    let detector_columns = sample_detector_columns(sample, detectors)?;

    let event_total = sample.dataset.event_count();
    let ranges = event_ranges(event_total);
    let chunks = ranges
        .par_iter()
        .map(|&(start, end)| {
            unmix_event_range(
                &detector_columns,
                components.len(),
                detectors.len(),
                reference_matrix,
                unmixing,
                start,
                end,
            )
        })
        .collect::<Vec<_>>();
    let UnmixedChunk {
        component_columns,
        residuals,
        negative_count,
        residual_squares,
        signal_squares,
        component_negatives,
    } = merge_unmixed_chunks(chunks, components.len(), event_total);

    let read_error = |source| AutoSpectralError::FcsRead {
        path: sample.path.clone(),
        source,
    };
    // Unmixing mixes the detectors: judge raw detector margins now, and
    // saturated scatter with them.
    let detector_indices = detectors
        .iter()
        .filter_map(|detector| sample.dataset.find_parameter(detector))
        .collect::<Vec<_>>();
    let margin_indices = cytiq_fcs::margin_channels(&sample.dataset, &detector_indices);
    let margin_pass =
        cytiq_fcs::raw_margin_pass(&sample.dataset, &margin_indices).map_err(read_error)?;
    let acquisition =
        cytiq_fcs::acquisition_id(&sample.path, &sample.dataset.text).map_err(read_error)?;
    let mask = EventMask::new(
        acquisition.clone(),
        margin_pass.clone(),
        cytiq_fcs::source_event_ids(&sample.dataset).map_err(read_error)?,
    )
    .with_filter("margin_pass", margin_pass.into_iter().map(Some).collect());
    let mut text_keywords =
        output_keywords(&sample.dataset, detectors, components).map_err(read_error)?;
    cytiq_fcs::set_acquisition(&mut text_keywords, &acquisition);

    let (mut parameters, mut columns) = preserved_columns(&sample.dataset, detectors);
    for (component, column) in components.iter().zip(component_columns) {
        parameters.push(FcsWriteParameter::new(component.name.clone()));
        columns.push(column.into_iter().map(f64::from).collect());
    }
    let negative_fraction = if event_total == 0 || components.is_empty() {
        0.0
    } else {
        negative_count as f64 / ((event_total * components.len()) as f64)
    };
    Ok(WorkingUnmixedSample {
        parameters,
        columns,
        text_keywords,
        mask,
        summary: SampleQc {
            filename: sample.row.filename.clone(),
            events_processed: event_total,
            residual_mean: mean(&residuals),
            residual_median: quantile(residuals.clone(), 0.5),
            residual_p95: quantile(residuals, 0.95),
            negative_fraction,
            detector_residual_rms: residual_squares
                .iter()
                .map(|v| (v / event_total.max(1) as f64).sqrt())
                .collect(),
            relative_residual_rms: (signal_squares.iter().sum::<f64>() > 0.0).then(|| {
                (residual_squares.iter().sum::<f64>() / signal_squares.iter().sum::<f64>()).sqrt()
            }),
            component_negative_fraction: component_negatives
                .iter()
                .map(|&v| v as f64 / event_total.max(1) as f64)
                .collect(),
            output_path: output_path.to_path_buf(),
        },
    })
}

fn unmix_event_range(
    detector_columns: &[&ColumnData],
    component_count: usize,
    detector_count: usize,
    reference_matrix: &DMatrix<f64>,
    unmixing: &DMatrix<f64>,
    start: usize,
    end: usize,
) -> UnmixedChunk {
    let chunk_len = end - start;
    let mut component_columns = vec![Vec::with_capacity(chunk_len); component_count];
    let mut residuals = Vec::with_capacity(chunk_len);
    let mut negative_count = 0_usize;
    let mut residual_squares = vec![0.0; detector_count];
    let mut signal_squares = vec![0.0; detector_count];
    let mut component_negatives = vec![0; component_count];
    let mut y = DVector::zeros(detector_count);
    let mut x = DVector::zeros(component_count);
    let mut reconstructed = DVector::zeros(detector_count);

    for row_index in start..end {
        for (i, column) in detector_columns.iter().enumerate() {
            y[i] = column.get_f64(row_index).expect("validated event row");
        }
        unmixing.mul_to(&y, &mut x);
        reference_matrix.mul_to(&x, &mut reconstructed);
        reconstructed -= &y;
        let residual = reconstructed.norm();
        for i in 0..detector_count {
            residual_squares[i] += reconstructed[i] * reconstructed[i];
            signal_squares[i] += y[i] * y[i];
        }
        residuals.push(residual);
        for (component_index, value) in x.iter().enumerate() {
            if *value < 0.0 {
                negative_count += 1;
                component_negatives[component_index] += 1;
            }
            component_columns[component_index].push(*value as f32);
        }
    }

    UnmixedChunk {
        component_columns,
        residuals,
        negative_count,
        residual_squares,
        signal_squares,
        component_negatives,
    }
}

fn merge_unmixed_chunks(
    chunks: Vec<UnmixedChunk>,
    component_count: usize,
    event_total: usize,
) -> UnmixedChunk {
    let mut component_columns = vec![Vec::with_capacity(event_total); component_count];
    let mut residuals = Vec::with_capacity(event_total);
    let mut negative_count = 0_usize;
    let detectors = chunks
        .first()
        .map_or(0, |chunk| chunk.residual_squares.len());
    let mut residual_squares = vec![0.0; detectors];
    let mut signal_squares = vec![0.0; detectors];
    let mut component_negatives = vec![0; component_count];

    for chunk in chunks {
        for (target, source) in component_columns.iter_mut().zip(chunk.component_columns) {
            target.extend(source);
        }
        residuals.extend(chunk.residuals);
        negative_count += chunk.negative_count;
        for (a, b) in residual_squares.iter_mut().zip(chunk.residual_squares) {
            *a += b;
        }
        for (a, b) in signal_squares.iter_mut().zip(chunk.signal_squares) {
            *a += b;
        }
        for (a, b) in component_negatives
            .iter_mut()
            .zip(chunk.component_negatives)
        {
            *a += b;
        }
    }

    UnmixedChunk {
        component_columns,
        residuals,
        negative_count,
        residual_squares,
        signal_squares,
        component_negatives,
    }
}

fn reference_diagnostics(
    matrix: &DMatrix<f64>,
    unmixing: &DMatrix<f64>,
    af_peak_detector: String,
    af_detector_means: Vec<f64>,
    fluorophore_condition_number: f64,
    af_peak_sensitivity: Option<AfPeakSensitivity>,
) -> ReferenceDiagnostics {
    let covariance = unmixing * unmixing.transpose();
    ReferenceDiagnostics {
        af_peak_detector,
        af_detector_means,
        fluorophore_condition_number,
        af_peak_sensitivity,
        singular_values: matrix
            .clone()
            .svd(false, false)
            .singular_values
            .iter()
            .copied()
            .collect(),
        spectral_cosine: (0..matrix.ncols())
            .map(|i| {
                (0..matrix.ncols())
                    .map(|j| {
                        let a = matrix.column(i);
                        let b = matrix.column(j);
                        a.dot(&b) / (a.norm() * b.norm())
                    })
                    .collect()
            })
            .collect(),
        unit_noise_covariance: (0..covariance.nrows())
            .map(|i| {
                (0..covariance.ncols())
                    .map(|j| covariance[(i, j)])
                    .collect()
            })
            .collect(),
    }
}

/// R's `which.max` over `values` without `excluded`: the first index of the
/// largest value (`Iterator::max_by` would return the last of equal maxima).
/// `None` when no index is left. The values are finite gated means.
fn first_maximum(values: &[f64], excluded: Option<usize>) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (index, value) in values.iter().enumerate() {
        if Some(index) != excluded && best.is_none_or(|top| *value > values[top]) {
            best = Some(index);
        }
    }
    best
}

/// [`AfPeakSensitivity`] of the AF reference `spectrum`, estimated on `peak`
/// from `events` of `columns`, against the detector `runner_up`. Never fails
/// the run: an undefined runner-up spectrum is reported as absent.
fn af_peak_sensitivity(
    path: &Path,
    (columns, events): (&[Vec<f64>], &[usize]),
    means: &[f64],
    (peak, runner_up): (usize, usize),
    detectors: &[String],
    spectrum: &[f64],
) -> AfPeakSensitivity {
    let relative_margin =
        (means[peak] != 0.0).then(|| (means[peak] - means[runner_up]) / means[peak].abs());
    let runner_up_spectrum_cosine = estimate_spectrum(path, &[(columns, events)], runner_up)
        .ok()
        .map(|alternative| cosine(spectrum, &alternative));
    let stable = runner_up_spectrum_cosine.map(|value| value >= AF_PEAK_COSINE_THRESHOLD);
    if stable == Some(false) {
        warn!(
            "autofluorescence spectrum depends on its peak detector: re-estimated on {} (mean {:.6} vs {:.6} on {}) its cosine is {:.6} < {AF_PEAK_COSINE_THRESHOLD}",
            detectors[runner_up],
            means[runner_up],
            means[peak],
            detectors[peak],
            runner_up_spectrum_cosine.unwrap_or(f64::NAN),
        );
    }
    AfPeakSensitivity {
        runner_up_detector: detectors[runner_up].clone(),
        relative_margin,
        runner_up_spectrum_cosine,
        cosine_threshold: AF_PEAK_COSINE_THRESHOLD,
        stable,
    }
}

fn cosine(left: &[f64], right: &[f64]) -> f64 {
    let dot = left.iter().zip(right).map(|(a, b)| a * b).sum::<f64>();
    let norm = |values: &[f64]| values.iter().map(|value| value * value).sum::<f64>().sqrt();
    dot / (norm(left) * norm(right))
}

/// `serde_json` writes a non-finite float as `null`; refuse to report one.
fn ensure_finite_diagnostics(summary: &AutoSpectralSummary) -> Result<(), AutoSpectralError> {
    let diagnostics = &summary.reference_diagnostics;
    let mut fields: Vec<(String, Vec<f64>)> = vec![
        ("condition_number".into(), vec![summary.condition_number]),
        (
            "reference_diagnostics.af_detector_means".into(),
            diagnostics.af_detector_means.clone(),
        ),
        (
            "reference_diagnostics.singular_values".into(),
            diagnostics.singular_values.clone(),
        ),
        (
            "reference_diagnostics.fluorophore_condition_number".into(),
            vec![diagnostics.fluorophore_condition_number],
        ),
        (
            "reference_diagnostics.spectral_cosine".into(),
            diagnostics.spectral_cosine.concat(),
        ),
        (
            "reference_diagnostics.unit_noise_covariance".into(),
            diagnostics.unit_noise_covariance.concat(),
        ),
    ];
    if let Some(sensitivity) = &diagnostics.af_peak_sensitivity {
        fields.push((
            "reference_diagnostics.af_peak_sensitivity".into(),
            [
                sensitivity.relative_margin,
                sensitivity.runner_up_spectrum_cosine,
            ]
            .into_iter()
            .flatten()
            .collect(),
        ));
    }
    for sample in &summary.samples {
        let name = |field: &str| format!("samples[{}].{field}", sample.filename);
        fields.extend([
            (
                name("residual"),
                vec![
                    sample.residual_mean,
                    sample.residual_median,
                    sample.residual_p95,
                    sample.negative_fraction,
                ],
            ),
            (
                name("detector_residual_rms"),
                sample.detector_residual_rms.clone(),
            ),
            (
                name("relative_residual_rms"),
                sample.relative_residual_rms.into_iter().collect(),
            ),
            (
                name("component_negative_fraction"),
                sample.component_negative_fraction.clone(),
            ),
        ]);
    }
    match fields
        .into_iter()
        .find(|(_, values)| values.iter().any(|value| !value.is_finite()))
    {
        Some((field, _)) => Err(AutoSpectralError::NonFiniteDiagnostic { field }),
        None => Ok(()),
    }
}

fn event_ranges(event_total: usize) -> Vec<(usize, usize)> {
    (0..event_total)
        .step_by(UNMIX_EVENT_CHUNK_SIZE)
        .map(|start| (start, (start + UNMIX_EVENT_CHUNK_SIZE).min(event_total)))
        .collect()
}

fn sample_output_paths(samples: &[SampleManifestRow], output_dir: &Path) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    samples
        .iter()
        .enumerate()
        .map(|(index, sample)| {
            let stem = Path::new(&sample.filename)
                .file_stem()
                .and_then(|value| value.to_str())
                .filter(|value| !value.trim().is_empty())
                .map_or_else(|| format!("sample_{}", index + 1), ToOwned::to_owned);
            let mut candidate = format!("{stem}.unmixed.fcs");
            if !seen.insert(candidate.clone()) {
                candidate = format!("{}-{}.unmixed.fcs", stem, index + 1);
                seen.insert(candidate.clone());
            }
            output_dir.join("unmixed").join(candidate)
        })
        .collect()
}

fn preserved_columns(
    dataset: &FcsDataset,
    detectors: &[String],
) -> (Vec<FcsWriteParameter>, Vec<Vec<f64>>) {
    let detector_set = detectors.iter().collect::<HashSet<_>>();
    let mut parameters = Vec::new();
    let mut columns = Vec::new();
    for (index, parameter) in dataset.parameters.iter().enumerate() {
        if detector_set.contains(&parameter.name) {
            continue;
        }
        parameters.push(FcsWriteParameter::from_source(parameter));
        columns.push(
            dataset
                .data
                .column(index)
                .expect("parameter index should have data column")
                .to_f64_vec(),
        );
    }

    (parameters, columns)
}

/// Source keywords that still describe the unmixed file. The spillover matrix
/// and cytiq stage keywords refer to detector channels that were replaced.
/// Source keywords that still describe the unmixed file, plus
/// `CYTIQ_UNMIXING` and the margin bounds of the passed-through channels. The
/// spillover matrix and earlier `CYTIQ_*` state refer to the replaced
/// detectors.
fn output_keywords(
    dataset: &FcsDataset,
    detectors: &[String],
    components: &[SpectralComponent],
) -> Result<Vec<(String, String)>, cytiq_fcs::Error> {
    let mut keywords = cytiq_fcs::carried_keywords(&dataset.text)
        .into_iter()
        .filter(|(key, _)| !cytiq_fcs::is_spillover_keyword(key) && !key.starts_with("CYTIQ_"))
        .collect::<Vec<_>>();
    let mut bounds = cytiq_fcs::dataset_margin_bounds(&dataset.text, &dataset.parameters)?;
    bounds.retain(|name, _| !detectors.contains(name));
    keywords.push((
        MARGINS_KEYWORD.to_owned(),
        cytiq_fcs::encode_margin_bounds(&bounds),
    ));
    let state = UnmixingState {
        components: components
            .iter()
            .map(|component| component.name.clone())
            .collect(),
        detectors: detectors.to_vec(),
    };
    keywords.push((UNMIXING_KEYWORD.to_owned(), state.to_keyword_value()));
    Ok(keywords)
}

fn reference_matrix(detector_count: usize, components: &[SpectralComponent]) -> DMatrix<f64> {
    let values = components
        .iter()
        .flat_map(|component| component.spectrum.iter().copied())
        .collect::<Vec<_>>();
    DMatrix::from_column_slice(detector_count, components.len(), &values)
}

fn condition_number(matrix: &DMatrix<f64>) -> Result<f64, AutoSpectralError> {
    let svd = matrix.clone().svd(false, false);
    let max = svd.singular_values.iter().copied().fold(0.0, f64::max);
    let min = svd
        .singular_values
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    if min <= SPECTRUM_EPSILON || !min.is_finite() || !max.is_finite() {
        return Err(AutoSpectralError::SingularReferenceMatrix);
    }

    Ok(max / min)
}

/// Least-squares unmixing matrix `A⁺ = R⁻¹Qᵀ` from the thin QR decomposition
/// `A = QR`, so that `abundances = A⁺ · detectors`. For a full-rank `A` this
/// equals `(AᵀA)⁻¹Aᵀ`, but forming `AᵀA` squares the condition number and
/// loses precision for similar spectra. (nalgebra's SVD was measured less
/// accurate than QR here.)
fn unmixing_matrix(reference_matrix: &DMatrix<f64>) -> Result<DMatrix<f64>, AutoSpectralError> {
    let qr = reference_matrix.clone().qr();
    qr.r()
        .solve_upper_triangular(&qr.q().transpose())
        .filter(|unmixing| unmixing.iter().all(|value| value.is_finite()))
        .ok_or(AutoSpectralError::SingularReferenceMatrix)
}

fn detector_columns(
    path: &Path,
    dataset: &FcsDataset,
    detectors: &[String],
) -> Result<Vec<Vec<f64>>, AutoSpectralError> {
    detectors
        .iter()
        .map(|detector| {
            let index = find_parameter_index(&dataset.parameters, detector).ok_or_else(|| {
                AutoSpectralError::MissingChannel {
                    path: path.to_path_buf(),
                    channel: detector.clone(),
                }
            })?;
            Ok(dataset
                .data
                .column(index)
                .expect("parameter index should have data column")
                .to_f64_vec())
        })
        .collect()
}

fn channel_column(
    path: &Path,
    dataset: &FcsDataset,
    channel: &str,
) -> Result<Vec<f64>, AutoSpectralError> {
    let index = find_parameter_index(&dataset.parameters, channel).ok_or_else(|| {
        AutoSpectralError::MissingChannel {
            path: path.to_path_buf(),
            channel: channel.to_owned(),
        }
    })?;
    Ok(dataset
        .data
        .column(index)
        .expect("parameter index should have data column")
        .to_f64_vec())
}

fn mean_spectrum(columns: &[Vec<f64>], indices: &[usize]) -> Vec<f64> {
    columns
        .iter()
        .map(|column| {
            indices.iter().map(|&index| column[index]).sum::<f64>() / (indices.len() as f64)
        })
        .collect()
}

/// The peak-normalised spectrum (`get.fluorophore.spectra`) of the events
/// `sets` select, each a pair of detector columns and event indices: robust
/// slopes against the `peak` detector, so unmixed abundances are in units of
/// the peak detector.
fn estimate_spectrum(
    path: &Path,
    sets: &[(&[Vec<f64>], &[usize])],
    peak: usize,
) -> Result<Vec<f64>, AutoSpectralError> {
    let detectors = sets.first().map_or(0, |(columns, _)| columns.len());
    let values = (0..detectors)
        .map(|detector| {
            sets.iter()
                .flat_map(|(columns, events)| events.iter().map(|&event| columns[detector][event]))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let columns = values.iter().map(Vec::as_slice).collect::<Vec<_>>();
    spectrum::spectrum(&columns, peak).ok_or_else(|| AutoSpectralError::ZeroSpectrum {
        path: path.to_path_buf(),
    })
}

/// FSC/SSC of `events`, the coordinates negatives are matched on.
fn scatter_points(
    path: &Path,
    dataset: &FcsDataset,
    events: &[usize],
    config: &AutoSpectralConfig,
) -> Result<Vec<[f64; 2]>, AutoSpectralError> {
    let fsc = channel_column(path, dataset, &config.fsc)?;
    let ssc = channel_column(path, dataset, &config.ssc)?;
    Ok(events
        .iter()
        .map(|&event| [fsc[event], ssc[event]])
        .collect())
}

fn infer_primary_channel(
    dye: &str,
    path: &Path,
    parameters: &[Parameter],
) -> Result<String, AutoSpectralError> {
    let normalized_dye = normalize_identifier(dye);
    let name_matches = parameters
        .iter()
        .filter(|parameter| normalize_identifier(&parameter.name) == normalized_dye)
        .collect::<Vec<_>>();
    if let Some(channel) = resolve_unique_primary_channel_match(path, dye, &name_matches)? {
        return Ok(channel);
    }

    let label_matches = parameters
        .iter()
        .filter(|parameter| {
            parameter
                .label
                .as_deref()
                .is_some_and(|label| normalize_identifier(label) == normalized_dye)
        })
        .collect::<Vec<_>>();
    if let Some(channel) = resolve_unique_primary_channel_match(path, dye, &label_matches)? {
        return Ok(channel);
    }

    Err(AutoSpectralError::PrimaryChannelNotFound {
        path: path.to_path_buf(),
        dye: dye.to_owned(),
        available_channels: parameters
            .iter()
            .map(display_parameter_identifier)
            .collect(),
    })
}

fn resolve_unique_primary_channel_match(
    path: &Path,
    dye: &str,
    matches: &[&Parameter],
) -> Result<Option<String>, AutoSpectralError> {
    match matches {
        [] => Ok(None),
        [parameter] => Ok(Some(parameter.name.clone())),
        _ => Err(AutoSpectralError::AmbiguousPrimaryChannel {
            path: path.to_path_buf(),
            dye: dye.to_owned(),
            matches: matches
                .iter()
                .map(|parameter| display_parameter_identifier(parameter))
                .collect(),
        }),
    }
}

fn display_parameter_identifier(parameter: &Parameter) -> String {
    match parameter.label.as_deref() {
        Some(label) if label != parameter.name => format!("{} [{}]", parameter.name, label),
        _ => parameter.name.clone(),
    }
}

fn is_auto_excluded_channel(channel: &str, config: &AutoSpectralConfig) -> bool {
    let normalized = normalize_identifier(channel);
    normalized == normalize_identifier(&config.fsc)
        || normalized == normalize_identifier(&config.ssc)
        || is_scatter_channel(&normalized)
        || AUTO_EXCLUDED_CHANNELS
            .iter()
            .any(|excluded| normalized == normalize_identifier(excluded))
}

fn is_scatter_channel(normalized_channel: &str) -> bool {
    normalized_channel.starts_with("fsc") || normalized_channel.starts_with("ssc")
}

fn find_parameter_index(parameters: &[Parameter], channel: &str) -> Option<usize> {
    parameters
        .iter()
        .position(|parameter| parameter.name == channel)
}

fn parallel_try_map<T, U, E, F>(items: &[T], stage: &str, worker: F) -> Result<Vec<U>, E>
where
    T: Sync,
    U: Send,
    E: Send,
    F: Fn(usize, &T) -> Result<U, E> + Sync + Send,
{
    if items.len() < 2 {
        return items
            .iter()
            .enumerate()
            .map(|(index, item)| worker(index, item))
            .collect();
    }

    debug!("parallelizing {stage} with rayon for {} tasks", items.len());
    items
        .par_iter()
        .enumerate()
        .map(|(index, item)| worker(index, item))
        .collect::<Vec<_>>()
        .into_iter()
        .collect()
}

/// R's default (type 7) quantile.
fn quantile(mut values: Vec<f64>, q: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    if values.is_empty() {
        return 0.0;
    }
    let position = (values.len() - 1) as f64 * q;
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    values[lower] + (position - lower as f64) * (values[upper] - values[lower])
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / (values.len() as f64)
    }
}

fn run_id() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    format!("autospectral-{seconds}")
}

#[cfg(test)]
mod tests {
    use nalgebra::DMatrix;

    use super::{AutoSpectralConfig, ComponentKind, SpectralComponent, parallel_try_map};

    #[test]
    fn reference_matrix_uses_components_as_columns() {
        let components = vec![
            SpectralComponent {
                name: "FITC".to_owned(),
                kind: ComponentKind::Fluorophore,
                spectrum: vec![1.0, 0.0, 0.0],
            },
            SpectralComponent {
                name: "PE".to_owned(),
                kind: ComponentKind::Fluorophore,
                spectrum: vec![0.0, 1.0, 0.0],
            },
        ];
        let matrix = super::reference_matrix(3, &components);
        assert_eq!(
            matrix,
            DMatrix::from_row_slice(3, 2, &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
        );
    }

    fn diagnostics_of(rows: usize, columns: usize, values: &[f64]) -> super::ReferenceDiagnostics {
        let matrix = DMatrix::from_row_slice(rows, columns, values);
        let unmixing = super::unmixing_matrix(&matrix).unwrap();
        super::reference_diagnostics(
            &matrix,
            &unmixing,
            "D1".to_owned(),
            vec![1.0; rows],
            1.0,
            None,
        )
    }

    fn assert_close(actual: &[f64], expected: &[f64]) {
        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected) {
            assert!((a - e).abs() <= 1e-12, "{actual:?} != {expected:?}");
        }
    }

    fn sorted_descending(values: &[f64]) -> Vec<f64> {
        let mut values = values.to_vec();
        values.sort_by(|a, b| b.total_cmp(a));
        values
    }

    /// An AF source: its spectrum and its amount in each event.
    type AfSource<'a> = (&'a [f64], fn(usize) -> f64);

    fn sensitivity_of(sources: &[AfSource<'_>]) -> super::AfPeakSensitivity {
        let detectors = sources[0].0.len();
        let events = (0..400).collect::<Vec<usize>>();
        let columns = (0..detectors)
            .map(|detector| {
                events
                    .iter()
                    .map(|&event| {
                        sources
                            .iter()
                            .map(|(spectrum, amount)| spectrum[detector] * amount(event))
                            .sum::<f64>()
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let means = super::mean_spectrum(&columns, &events);
        let peak = super::first_maximum(&means, None).unwrap();
        let runner_up = super::first_maximum(&means, Some(peak)).unwrap();
        let path = std::path::Path::new("af.fcs");
        let spectrum = super::estimate_spectrum(path, &[(&columns, &events)], peak).unwrap();
        let names = (0..detectors).map(|d| format!("D{d}")).collect::<Vec<_>>();
        super::af_peak_sensitivity(
            path,
            (&columns, &events),
            &means,
            (peak, runner_up),
            &names,
            &spectrum,
        )
    }

    #[test]
    fn first_maximum_returns_the_first_of_equal_maxima() {
        assert_eq!(super::first_maximum(&[1.0, 3.0, 3.0, 2.0], None), Some(1));
        assert_eq!(
            super::first_maximum(&[1.0, 3.0, 3.0, 2.0], Some(1)),
            Some(2)
        );
        assert_eq!(
            super::first_maximum(&[1.0, 3.0, 2.0, 3.0], Some(1)),
            Some(3)
        );
        // R's `which.max(c(-0, 0))` is 1: the zeros compare equal.
        assert_eq!(super::first_maximum(&[-0.0, 0.0], None), Some(0));
        assert_eq!(super::first_maximum(&[5.0], Some(0)), None);
        assert_eq!(super::first_maximum(&[], None), None);
    }

    #[test]
    fn tied_af_peak_follows_which_max() {
        // D1 and D2 hold bit-identical columns: R's `which.max` takes D1, and
        // the runner-up is D2 with a zero margin and the same spectrum.
        let sensitivity = sensitivity_of(&[(&[0.2, 1.0, 1.0, 0.5], |event| {
            100.0 + (event * 37 % 101) as f64
        })]);
        assert_eq!(sensitivity.runner_up_detector, "D2");
        assert_eq!(sensitivity.relative_margin, Some(0.0));
        assert!(sensitivity.runner_up_spectrum_cosine.unwrap() >= 1.0 - 1e-12);
        assert_eq!(sensitivity.stable, Some(true));
    }

    #[test]
    fn runner_up_takes_the_first_of_tied_detectors() {
        // D0 and D2 tie behind the D1 peak: the runner-up is the first, D0.
        let sensitivity = sensitivity_of(&[(&[0.6, 1.0, 0.6, 0.1], |event| {
            100.0 + (event * 37 % 101) as f64
        })]);
        assert_eq!(sensitivity.runner_up_detector, "D0");
    }

    #[test]
    fn single_component_af_is_insensitive_to_the_peak_detector() {
        // One AF source: D1 and D2 within 2%; either regression basis gives
        // the same normalised spectrum.
        let sensitivity = sensitivity_of(&[(&[0.2, 1.0, 0.98, 0.5], |event| {
            100.0 + (event * 37 % 101) as f64
        })]);
        assert_eq!(sensitivity.runner_up_detector, "D2");
        assert!((sensitivity.relative_margin.unwrap() - 0.02).abs() < 1e-12);
        assert!(sensitivity.runner_up_spectrum_cosine.unwrap() >= 1.0 - 1e-12);
        assert_eq!(sensitivity.stable, Some(true));
    }

    #[test]
    fn two_component_af_with_near_tied_peaks_is_flagged() {
        // Two independent AF sources peaking on different detectors with
        // near-equal means: the argmax choice changes the reference.
        let sensitivity = sensitivity_of(&[
            (&[1.0, 0.3, 0.1, 0.05], |event| {
                50.0 + (event * 37 % 101) as f64
            }),
            (&[0.05, 0.2, 1.0, 0.4], |event| {
                49.0 + (event * 53 % 97) as f64
            }),
        ]);
        assert!(sensitivity.relative_margin.unwrap() < 0.05);
        let cosine = sensitivity.runner_up_spectrum_cosine.unwrap();
        assert!(cosine < super::AF_PEAK_COSINE_THRESHOLD, "{cosine}");
        assert_eq!(sensitivity.stable, Some(false));
    }

    /// Unmix `events` (each a detector vector) with `reference` through the
    /// production per-event path.
    fn unmix_rows(reference: &DMatrix<f64>, events: &[Vec<f64>]) -> super::UnmixedChunk {
        let columns = (0..reference.nrows())
            .map(|detector| {
                cytiq_fcs::ColumnData::F64(events.iter().map(|event| event[detector]).collect())
            })
            .collect::<Vec<_>>();
        let columns = columns.iter().collect::<Vec<_>>();
        let unmixing = super::unmixing_matrix(reference).unwrap();
        super::unmix_event_range(
            &columns,
            reference.ncols(),
            reference.nrows(),
            reference,
            &unmixing,
            0,
            events.len(),
        )
    }

    /// Detectors are rows; the last column is shaped like autofluorescence.
    fn six_detector_reference() -> DMatrix<f64> {
        DMatrix::from_row_slice(
            6,
            3,
            &[
                1.0, 0.1, 0.6, //
                0.4, 0.3, 1.0, //
                0.1, 1.0, 0.8, //
                0.05, 0.6, 0.5, //
                0.0, 0.2, 0.3, //
                0.02, 0.05, 0.2,
            ],
        )
    }

    fn mixed(reference: &DMatrix<f64>, abundances: &[f64]) -> Vec<f64> {
        (reference * nalgebra::DVector::from_column_slice(abundances))
            .iter()
            .copied()
            .collect()
    }

    fn close_to_f32(actual: f32, expected: f64) -> bool {
        (f64::from(actual) - expected).abs() <= f64::from(f32::EPSILON) * expected.abs().max(1e-30)
    }

    #[test]
    fn noise_free_events_in_span_unmix_exactly() {
        let reference = six_detector_reference();
        let abundances = [[10.0, 20.0, 3.0], [5.0, -2.0, 7.0], [-1.0, 0.5, 4.0]];
        let events = abundances
            .iter()
            .map(|a| mixed(&reference, a))
            .collect::<Vec<_>>();
        let chunk = unmix_rows(&reference, &events);
        for (event, a) in abundances.iter().enumerate() {
            for (component, &expected) in a.iter().enumerate() {
                let actual = chunk.component_columns[component][event];
                assert!(close_to_f32(actual, expected), "{actual} vs {expected}");
            }
            let norm = events[event].iter().map(|v| v * v).sum::<f64>().sqrt();
            assert!(
                chunk.residuals[event] <= 1e-12 * norm,
                "{}",
                chunk.residuals[event]
            );
        }
        assert_eq!(chunk.negative_count, 2);
        assert_eq!(chunk.component_negatives, vec![1, 1, 0]);
    }

    #[test]
    fn residual_is_the_out_of_span_component() {
        let reference = six_detector_reference();
        let unmixing = super::unmixing_matrix(&reference).unwrap();
        // n = v − A·A⁺·v is orthogonal to every spectrum; unit length.
        let v = nalgebra::DVector::from_column_slice(&[0.3, -0.2, 0.5, 1.0, -0.7, 0.4]);
        let mut n = &v - &reference * (&unmixing * &v);
        n /= n.norm();
        let abundances = [[10.0, 20.0, 3.0], [5.0, -2.0, 7.0]];
        let offsets = [4.0, -2.5];
        let events = abundances
            .iter()
            .zip(offsets)
            .map(|(a, c)| {
                mixed(&reference, a)
                    .iter()
                    .zip(n.iter())
                    .map(|(y, n)| y + c * n)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let chunk = unmix_rows(&reference, &events);
        for (event, (a, c)) in abundances.iter().zip(offsets).enumerate() {
            assert!((chunk.residuals[event] - c.abs()).abs() <= 1e-12 * c.abs());
            for (component, &expected) in a.iter().enumerate() {
                let actual = chunk.component_columns[component][event];
                assert!(close_to_f32(actual, expected), "{actual} vs {expected}");
            }
        }
        let offset_squares = offsets.iter().map(|c| c * c).sum::<f64>();
        for detector in 0..6 {
            let expected = offset_squares * n[detector] * n[detector];
            let actual = chunk.residual_squares[detector];
            assert!(
                (actual - expected).abs() <= 1e-12 * offset_squares,
                "{actual} vs {expected}"
            );
            let signal = events
                .iter()
                .map(|e| e[detector] * e[detector])
                .sum::<f64>();
            assert!((chunk.signal_squares[detector] - signal).abs() <= 1e-12 * signal);
        }
    }

    #[test]
    fn autofluorescence_only_events_unmix_to_zero_fluorophores() {
        // Upstream's `benchmark_af_spectra` criterion: an unstained event
        // that is exactly the AF spectrum has no fluorophore signal.
        let reference = six_detector_reference();
        let af = reference.column(2).iter().copied().collect::<Vec<_>>();
        let levels = [150.0, 2_000.0, 40_000.0];
        let events = levels
            .iter()
            .map(|s| af.iter().map(|value| s * value).collect::<Vec<_>>())
            .collect::<Vec<_>>();
        let chunk = unmix_rows(&reference, &events);
        for (event, level) in levels.iter().enumerate() {
            for component in 0..2 {
                let value = f64::from(chunk.component_columns[component][event]);
                assert!(value.abs() <= 1e-12 * level, "{value}");
            }
            assert!(close_to_f32(chunk.component_columns[2][event], *level));
        }
    }

    #[test]
    fn af_spectrum_is_unchanged_by_power_of_two_scaling() {
        // Scaling every detector by 4 scales each sum, median and slope term
        // exactly, so the peak-normalised spectrum is bitwise the same.
        let events = (0..300).collect::<Vec<usize>>();
        let sources: [AfSource<'_>; 2] = [
            (&[1.0, 0.3, 0.1, 0.05], |event| {
                50.0 + (event * 37 % 101) as f64
            }),
            (&[0.05, 0.2, 1.0, 0.4], |event| {
                49.0 + (event * 53 % 97) as f64
            }),
        ];
        let columns = |scale: f64| {
            (0..4)
                .map(|detector| {
                    events
                        .iter()
                        .map(|&event| {
                            scale
                                * sources
                                    .iter()
                                    .map(|(spectrum, amount)| spectrum[detector] * amount(event))
                                    .sum::<f64>()
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let path = std::path::Path::new("af.fcs");
        let (base, scaled) = (columns(1.0), columns(4.0));
        for peak in 0..4 {
            let expected = super::estimate_spectrum(path, &[(&base, &events)], peak).unwrap();
            let actual = super::estimate_spectrum(path, &[(&scaled, &events)], peak).unwrap();
            assert_eq!(
                actual.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                expected.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn square_reference_diagnostics_match_closed_form() {
        // Detectors are rows: components (1, 0) and (0.5, 1).
        let diagnostics = diagnostics_of(2, 2, &[1.0, 0.5, 0.0, 1.0]);
        let root17 = 17.0_f64.sqrt();
        assert_close(
            &sorted_descending(&diagnostics.singular_values),
            &[(root17 + 1.0) / 4.0, (root17 - 1.0) / 4.0],
        );
        let cosine = 1.0 / 5.0_f64.sqrt();
        assert_close(&diagnostics.spectral_cosine[0], &[1.0, cosine]);
        assert_close(&diagnostics.spectral_cosine[1], &[cosine, 1.0]);
        // A⁻¹ = [[1, -0.5], [0, 1]], so A⁻¹A⁻ᵀ:
        assert_close(&diagnostics.unit_noise_covariance[0], &[1.25, -0.5]);
        assert_close(&diagnostics.unit_noise_covariance[1], &[-0.5, 1.0]);
    }

    #[test]
    fn tall_reference_noise_covariance_is_the_inverse_gram() {
        // Components (1, 0, 1) and (0, 1, 1): AᵀA = [[2, 1], [1, 2]].
        let diagnostics = diagnostics_of(3, 2, &[1.0, 0.0, 0.0, 1.0, 1.0, 1.0]);
        assert_close(
            &sorted_descending(&diagnostics.singular_values),
            &[3.0_f64.sqrt(), 1.0],
        );
        assert_close(&diagnostics.spectral_cosine[0], &[1.0, 0.5]);
        assert_close(
            &diagnostics.unit_noise_covariance[0],
            &[2.0 / 3.0, -1.0 / 3.0],
        );
        assert_close(
            &diagnostics.unit_noise_covariance[1],
            &[-1.0 / 3.0, 2.0 / 3.0],
        );
    }

    #[test]
    fn qr_solver_matches_normal_equations_when_well_conditioned() {
        let reference = DMatrix::from_row_slice(
            4,
            3,
            &[1.0, 0.1, 0.2, 0.3, 1.0, 0.2, 0.0, 0.4, 1.0, 0.2, 0.1, 0.3],
        );
        let normal = (reference.transpose() * &reference)
            .try_inverse()
            .expect("gram should invert")
            * reference.transpose();
        let qr = super::unmixing_matrix(&reference).expect("matrix should invert");
        assert!((normal - qr).abs().max() < 1e-12);
    }

    #[test]
    fn qr_solver_keeps_precision_for_similar_spectra() {
        // Two spectra that differ by 1e-6: κ ≈ 2.5e6. The normal equations
        // work with κ² and recover the coefficients to ~5e-5; QR to ~1e-9.
        let reference = DMatrix::from_row_slice(3, 2, &[1.0, 1.0, 0.5, 0.5 + 1.0e-6, 0.25, 0.25]);
        let coefficients = nalgebra::DVector::from_vec(vec![3.0, 7.0]);
        let observed = &reference * &coefficients;
        let recovered =
            super::unmixing_matrix(&reference).expect("matrix should invert") * observed;
        for (actual, expected) in recovered.iter().zip(coefficients.iter()) {
            assert!((actual - expected).abs() < 1e-7, "{actual} vs {expected}");
        }
    }

    #[test]
    fn ols_solver_recovers_known_coefficients() {
        let reference =
            DMatrix::from_row_slice(3, 3, &[1.0, 0.1, 0.2, 0.0, 1.0, 0.2, 0.0, 0.1, 1.0]);
        let unmixing = super::unmixing_matrix(&reference).expect("matrix should invert");
        let coefficients = nalgebra::DVector::from_vec(vec![10.0, 20.0, 3.0]);
        let observed = &reference * &coefficients;
        let recovered = unmixing * observed;
        for (actual, expected) in recovered.iter().zip(coefficients.iter()) {
            assert!((actual - expected).abs() < 1e-9);
        }
    }

    #[test]
    fn detector_inference_excludes_scatter_channel_variants() {
        let config = AutoSpectralConfig::new("out".into());

        assert!(super::is_auto_excluded_channel("FSC-A", &config));
        assert!(super::is_auto_excluded_channel("FSC-H", &config));
        assert!(super::is_auto_excluded_channel("SSC-A", &config));
        assert!(super::is_auto_excluded_channel("SSC-B-A", &config));
        assert!(super::is_auto_excluded_channel("SSC-B-H", &config));
        assert!(!super::is_auto_excluded_channel("R1-A", &config));
        assert!(!super::is_auto_excluded_channel("YG9-A", &config));
    }

    #[test]
    fn parallel_try_map_preserves_input_order() {
        let values = [7, 3, 9, 1];
        let mapped = parallel_try_map(&values, "test", |index, value| {
            Ok::<_, &'static str>(format!("{index}:{value}"))
        })
        .expect("parallel map should succeed");

        assert_eq!(mapped, vec!["0:7", "1:3", "2:9", "3:1"]);
    }

    #[test]
    fn parallel_try_map_collects_errors_in_input_order() {
        let values = [0, 1, 2];
        let error = parallel_try_map(&values, "test", |index, value| {
            if *value == 1 {
                Err("expected error")
            } else if index == 2 {
                Err("later error")
            } else {
                Ok(*value)
            }
        })
        .expect_err("parallel map should surface the first ordered error");

        assert_eq!(error, "expected error");
    }
}
