use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::AutoSpectralError;

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ControlManifestRow {
    pub filename: String,
    #[serde(alias = "fluorophore")]
    pub dye: String,
    #[serde(default, alias = "channel", deserialize_with = "empty_string_is_none")]
    pub primary_channel: Option<String>,
}

/// A row of the controls CSV, including the `AutoSpectral` control-file columns
/// that change which events a spectrum is fitted from. The model has one
/// answer to each: cell controls, whose negatives are scatter-matched events
/// of the autofluorescence control. Those columns are read only to refuse any
/// other value rather than ignore it.
#[derive(Deserialize)]
struct ControlFileRow {
    filename: String,
    #[serde(alias = "fluorophore")]
    dye: String,
    #[serde(default, alias = "channel", deserialize_with = "empty_string_is_none")]
    primary_channel: Option<String>,
    #[serde(
        default,
        rename = "control.type",
        alias = "control_type",
        deserialize_with = "empty_string_is_none"
    )]
    control_type: Option<String>,
    #[serde(
        default,
        rename = "universal.negative",
        alias = "universal_negative",
        deserialize_with = "empty_string_is_none"
    )]
    universal_negative: Option<String>,
}

impl ControlFileRow {
    fn into_row(self) -> ControlManifestRow {
        ControlManifestRow {
            filename: self.filename,
            dye: self.dye,
            primary_channel: self.primary_channel,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SampleManifestRow {
    pub filename: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DetectorSpec {
    pub channel: String,
    #[serde(default, deserialize_with = "empty_string_is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub wavelength: Option<f64>,
}

/// Read and validate the controls manifest CSV.
///
/// # Errors
///
/// Returns an error if the file cannot be read, parsed, or fails validation.
pub fn read_controls_manifest(
    path: impl AsRef<Path>,
) -> Result<Vec<ControlManifestRow>, AutoSpectralError> {
    let path = path.as_ref();
    let reader =
        csv::Reader::from_path(path).map_err(|source| AutoSpectralError::ControlsManifestRead {
            path: path.to_path_buf(),
            source,
        })?;
    controls_from_reader(path, reader)
}

fn controls_from_reader<R: std::io::Read>(
    path: &Path,
    mut reader: csv::Reader<R>,
) -> Result<Vec<ControlManifestRow>, AutoSpectralError> {
    let mut file_rows = Vec::new();
    for record in reader.deserialize() {
        let row: ControlFileRow =
            record.map_err(|source| AutoSpectralError::ControlsManifestRead {
                path: path.to_path_buf(),
                source,
            })?;
        file_rows.push(row);
    }
    let columns = file_rows
        .iter()
        .map(|row| (row.control_type.clone(), row.universal_negative.clone()))
        .collect::<Vec<_>>();
    let rows = file_rows
        .into_iter()
        .map(ControlFileRow::into_row)
        .collect::<Vec<_>>();
    validate_controls_manifest(&rows)?;
    validate_control_file_columns(&rows, &columns)?;
    Ok(rows)
}

/// Refuse `AutoSpectral` control-file values the model does not apply: a
/// control type other than cells, a universal negative other than the
/// autofluorescence control, and a `Negative` row (`AutoSpectral`'s universal
/// negative without autofluorescence).
fn validate_control_file_columns(
    rows: &[ControlManifestRow],
    columns: &[(Option<String>, Option<String>)],
) -> Result<(), AutoSpectralError> {
    let autofluorescence = rows
        .iter()
        .find(|row| is_autofluorescence_dye(&row.dye))
        .map_or("", |row| row.filename.as_str());
    for (index, (row, (control_type, negative))) in rows.iter().zip(columns).enumerate() {
        let unsupported = |column: &'static str, value: &str, reason: String| {
            AutoSpectralError::UnsupportedControlColumn {
                row: index + 1,
                filename: row.filename.clone(),
                column,
                value: value.to_owned(),
                reason,
            }
        };
        if normalize_identifier(&row.dye) == "negative" {
            return Err(unsupported(
                "dye",
                &row.dye,
                format!("the only negative is the autofluorescence control `{autofluorescence}`"),
            ));
        }
        if let Some(value) = control_type.as_deref()
            && !value.eq_ignore_ascii_case("cells")
        {
            return Err(unsupported(
                "control.type",
                value,
                "every control is fitted as a cell control; bead controls are not supported"
                    .to_owned(),
            ));
        }
        if let Some(value) = negative.as_deref()
            && value != autofluorescence
        {
            return Err(unsupported(
                "universal.negative",
                value,
                format!(
                    "every control takes its negatives from the autofluorescence control `{autofluorescence}`"
                ),
            ));
        }
    }
    Ok(())
}

/// Read and validate the samples manifest CSV.
///
/// # Errors
///
/// Returns an error if the file cannot be read, parsed, or fails validation.
pub fn read_samples_manifest(
    path: impl AsRef<Path>,
) -> Result<Vec<SampleManifestRow>, AutoSpectralError> {
    let path = path.as_ref();
    let mut reader =
        csv::Reader::from_path(path).map_err(|source| AutoSpectralError::SamplesManifestRead {
            path: path.to_path_buf(),
            source,
        })?;
    let mut rows = Vec::new();
    for record in reader.deserialize() {
        let row = record.map_err(|source| AutoSpectralError::SamplesManifestRead {
            path: path.to_path_buf(),
            source,
        })?;
        rows.push(row);
    }
    validate_samples_manifest(&rows)?;
    Ok(rows)
}

/// Read and validate the detectors manifest CSV.
///
/// # Errors
///
/// Returns an error if the file cannot be read, parsed, or fails validation.
pub fn read_detectors_manifest(
    path: impl AsRef<Path>,
) -> Result<Vec<DetectorSpec>, AutoSpectralError> {
    let path = path.as_ref();
    let mut reader = csv::Reader::from_path(path).map_err(|source| {
        AutoSpectralError::DetectorsManifestRead {
            path: path.to_path_buf(),
            source,
        }
    })?;
    let mut rows = Vec::new();
    for record in reader.deserialize() {
        let row = record.map_err(|source| AutoSpectralError::DetectorsManifestRead {
            path: path.to_path_buf(),
            source,
        })?;
        rows.push(row);
    }
    validate_detectors_manifest(&rows)?;
    Ok(rows)
}

fn validate_controls_manifest(rows: &[ControlManifestRow]) -> Result<(), AutoSpectralError> {
    if rows.is_empty() {
        return Err(AutoSpectralError::EmptyControlsManifest);
    }

    let mut seen_dyes = HashSet::new();
    let mut autofluorescence_count = 0_usize;
    for (index, row) in rows.iter().enumerate() {
        let row_number = index + 1;
        validate_filename("controls", row_number, &row.filename)?;
        if row.dye.trim().is_empty() {
            return Err(AutoSpectralError::EmptyManifestField {
                manifest: "controls",
                row: row_number,
                field: "dye",
            });
        }
        if row
            .primary_channel
            .as_deref()
            .is_some_and(|primary_channel| primary_channel.trim().is_empty())
        {
            return Err(AutoSpectralError::EmptyManifestField {
                manifest: "controls",
                row: row_number,
                field: "primary_channel",
            });
        }
        if !seen_dyes.insert(row.dye.clone()) {
            return Err(AutoSpectralError::DuplicateDye {
                value: row.dye.clone(),
            });
        }
        if is_autofluorescence_dye(&row.dye) {
            autofluorescence_count += 1;
        }
    }

    match autofluorescence_count {
        0 => Err(AutoSpectralError::MissingAutofluorescenceControl),
        1 if rows.len() > 1 => Ok(()),
        1 => Err(AutoSpectralError::NoSingleStainControls),
        _ => Err(AutoSpectralError::DuplicateAutofluorescenceControl),
    }
}

fn validate_samples_manifest(rows: &[SampleManifestRow]) -> Result<(), AutoSpectralError> {
    if rows.is_empty() {
        return Err(AutoSpectralError::EmptySamplesManifest);
    }

    for (index, row) in rows.iter().enumerate() {
        validate_filename("samples", index + 1, &row.filename)?;
    }

    Ok(())
}

fn validate_detectors_manifest(rows: &[DetectorSpec]) -> Result<(), AutoSpectralError> {
    if rows.is_empty() {
        return Err(AutoSpectralError::EmptyDetectorsManifest);
    }

    let mut seen_channels = HashSet::new();
    for (index, row) in rows.iter().enumerate() {
        let row_number = index + 1;
        if row.channel.trim().is_empty() {
            return Err(AutoSpectralError::EmptyManifestField {
                manifest: "detectors",
                row: row_number,
                field: "channel",
            });
        }
        if !seen_channels.insert(row.channel.clone()) {
            return Err(AutoSpectralError::DuplicateDetectorChannel {
                value: row.channel.clone(),
            });
        }
    }

    Ok(())
}

fn validate_filename(
    manifest: &'static str,
    row: usize,
    filename: &str,
) -> Result<(), AutoSpectralError> {
    if filename.trim().is_empty() {
        return Err(AutoSpectralError::EmptyManifestField {
            manifest,
            row,
            field: "filename",
        });
    }
    if PathBuf::from(filename).is_absolute() {
        return Err(AutoSpectralError::AbsoluteManifestFilename {
            manifest,
            row,
            filename: filename.to_owned(),
        });
    }

    Ok(())
}

pub(crate) fn is_autofluorescence_dye(dye: &str) -> bool {
    matches!(
        normalize_identifier(dye).as_str(),
        "autofluorescence" | "af"
    )
}

pub(crate) fn normalize_identifier(value: &str) -> String {
    let normalized = value.trim().to_ascii_lowercase();
    for suffix in ["-a", "-h", "-w"] {
        if let Some(stripped) = normalized.strip_suffix(suffix) {
            return stripped.to_owned();
        }
    }

    normalized
}

fn empty_string_is_none<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{ControlManifestRow, SampleManifestRow};
    use crate::AutoSpectralError;

    fn control(filename: &str, dye: &str) -> ControlManifestRow {
        ControlManifestRow {
            filename: filename.to_owned(),
            dye: dye.to_owned(),
            primary_channel: None,
        }
    }

    #[test]
    fn controls_require_autofluorescence() {
        let error = super::validate_controls_manifest(&[control("fitc.fcs", "FITC")])
            .expect_err("missing AF should fail");
        assert!(matches!(
            error,
            AutoSpectralError::MissingAutofluorescenceControl
        ));
    }

    #[test]
    fn controls_require_single_stains() {
        let error =
            super::validate_controls_manifest(&[control("unstained.fcs", "Autofluorescence")])
                .expect_err("AF-only manifest should fail");
        assert!(matches!(error, AutoSpectralError::NoSingleStainControls));
    }

    #[test]
    fn controls_reject_duplicate_dyes() {
        let rows = [
            control("unstained.fcs", "Autofluorescence"),
            control("a.fcs", "FITC"),
            control("b.fcs", "FITC"),
        ];
        let error = super::validate_controls_manifest(&rows).expect_err("duplicate should fail");
        assert!(matches!(error, AutoSpectralError::DuplicateDye { .. }));
    }

    #[test]
    fn controls_accept_explicit_primary_channel() {
        let rows = [
            control("unstained.fcs", "Autofluorescence"),
            ControlManifestRow {
                filename: "apc.fcs".to_owned(),
                dye: "APC".to_owned(),
                primary_channel: Some("R1-A".to_owned()),
            },
        ];
        super::validate_controls_manifest(&rows).expect("explicit channel should validate");
    }

    #[test]
    fn controls_deserialize_autospectral_column_names() {
        let csv = "filename,fluorophore,channel\nunstained.fcs,AF,\napc.fcs,APC,R1-A\n";
        let mut reader = csv::Reader::from_reader(Cursor::new(csv));
        let rows = reader
            .deserialize()
            .collect::<Result<Vec<ControlManifestRow>, _>>()
            .expect("controls should deserialize");

        assert_eq!(rows[0].dye, "AF");
        assert_eq!(rows[0].primary_channel, None);
        assert_eq!(rows[1].dye, "APC");
        assert_eq!(rows[1].primary_channel.as_deref(), Some("R1-A"));
        super::validate_controls_manifest(&rows).expect("AF alias should validate");
    }

    fn controls_csv(csv: &str) -> Result<Vec<ControlManifestRow>, AutoSpectralError> {
        super::controls_from_reader(
            std::path::Path::new("controls.csv"),
            csv::Reader::from_reader(Cursor::new(csv.to_owned())),
        )
    }

    const CONTROL_FILE: &str = "filename,fluorophore,marker,channel,control.type,universal.negative,large.gate,is.viability\n";

    #[test]
    fn autospectral_control_files_of_cell_controls_and_the_af_negative_validate() {
        let rows = controls_csv(&format!(
            "{CONTROL_FILE}fitc.fcs,FITC,CD3,B2-A,cells,unstained.fcs,TRUE,\nunstained.fcs,AF,,,Cells,unstained.fcs,,\npe.fcs,PE,CD4,,,,,\n"
        ))
        .expect("cell controls with the AF negative should validate");
        assert_eq!(rows[0].primary_channel.as_deref(), Some("B2-A"));
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn autospectral_control_values_the_model_does_not_apply_are_refused() {
        for (row, column) in [
            ("fitc.fcs,FITC,CD3,,beads,,,", "control.type"),
            (
                "fitc.fcs,FITC,CD3,,cells,beads-negative.fcs,,",
                "universal.negative",
            ),
            ("negative.fcs,Negative,,,cells,,,", "dye"),
        ] {
            let error = controls_csv(&format!(
                "{CONTROL_FILE}unstained.fcs,AF,,,cells,,,\n{row}\npe.fcs,PE,,,,,,\n"
            ))
            .expect_err("unsupported value should fail");
            assert!(
                matches!(&error, AutoSpectralError::UnsupportedControlColumn { row: 2, column: found, .. } if *found == column),
                "{error}"
            );
        }
    }

    #[test]
    fn samples_reject_absolute_paths() {
        let rows = [SampleManifestRow {
            filename: "/tmp/sample.fcs".to_owned(),
        }];
        let error = super::validate_samples_manifest(&rows).expect_err("absolute should fail");
        assert!(matches!(
            error,
            AutoSpectralError::AbsoluteManifestFilename { .. }
        ));
    }
}
