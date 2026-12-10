// SPDX-License-Identifier: LGPL-2.1

//! Camera to XYZ D50 as in chapter 6 of the DNG specification

use crate::{
  camera_profile::{CalibrationSlot, IlluminantData, illuminant_temperature},
  dng::profile_render::HueSatMap,
  imgop::{
    chromatic_adaption::bradford_adaption_xyz,
    matrix::{diagonal, identity, invert, multiply, multiply_vector, pseudo_inverse, transform_1d},
    xyz::{CIE_1931_TRISTIMULUS_D50, CIE_1931_WHITE_POINT_D50, Illuminant, xy_to_XYZ},
  },
};

/// Isotemperature lines (reciprocal megakelvin, u, v, slope), Wyszecki & Stiles, Color Science
const ROBERTSON: [[f64; 4]; 31] = [
  [0.0, 0.18006, 0.26352, -0.24341],
  [10.0, 0.18066, 0.26589, -0.25479],
  [20.0, 0.18133, 0.26846, -0.26876],
  [30.0, 0.18208, 0.27119, -0.28539],
  [40.0, 0.18293, 0.27407, -0.30470],
  [50.0, 0.18388, 0.27709, -0.32675],
  [60.0, 0.18494, 0.28021, -0.35156],
  [70.0, 0.18611, 0.28342, -0.37915],
  [80.0, 0.18740, 0.28668, -0.40955],
  [90.0, 0.18880, 0.28997, -0.44278],
  [100.0, 0.19032, 0.29326, -0.47888],
  [125.0, 0.19462, 0.30141, -0.58204],
  [150.0, 0.19962, 0.30921, -0.70471],
  [175.0, 0.20525, 0.31647, -0.84901],
  [200.0, 0.21142, 0.32312, -1.0182],
  [225.0, 0.21807, 0.32909, -1.2168],
  [250.0, 0.22511, 0.33439, -1.4512],
  [275.0, 0.23247, 0.33904, -1.7298],
  [300.0, 0.24010, 0.34308, -2.0637],
  [325.0, 0.24702, 0.34655, -2.4681],
  [350.0, 0.25591, 0.34951, -2.9641],
  [375.0, 0.26400, 0.35200, -3.5814],
  [400.0, 0.27218, 0.35407, -4.3633],
  [425.0, 0.28039, 0.35577, -5.3762],
  [450.0, 0.28863, 0.35714, -6.7262],
  [475.0, 0.29685, 0.35823, -8.5955],
  [500.0, 0.30505, 0.35907, -11.324],
  [525.0, 0.31320, 0.35968, -15.628],
  [550.0, 0.32129, 0.36011, -23.325],
  [575.0, 0.32931, 0.36038, -40.770],
  [600.0, 0.33724, 0.36051, -116.45],
];

/// Correlated color temperature of x-y chromaticity by Robertson's method
fn xy_temperature([x, y]: [f32; 2]) -> f32 {
  let (x, y) = (x as f64, y as f64);
  let (u, v) = (2.0 * x / (1.5 - x + 6.0 * y), 3.0 * y / (1.5 - x + 6.0 * y));
  let mut last_dt = 0.0;
  for i in 1..ROBERTSON.len() {
    let [r, line_u, line_v, slope] = ROBERTSON[i];
    let dt = ((v - line_v) - (u - line_u) * slope) / (1.0 + slope * slope).sqrt();
    if dt <= 0.0 || i == ROBERTSON.len() - 1 {
      let f = if i == 1 { 0.0 } else { -dt.min(0.0) / (last_dt - dt.min(0.0)) };
      return (1.0e6 / (ROBERTSON[i - 1][0] * f + r * (1.0 - f))) as f32;
    }
    last_dt = dt;
  }
  unreachable!()
}

fn slot_temperature(slot: &CalibrationSlot<'_>) -> f32 {
  match (slot.illuminant, slot.illuminant_data) {
    (Illuminant::Other, Some(IlluminantData::Xy { x, y })) => xy_temperature([*x, *y]),
    (illuminant, _) => illuminant_temperature(illuminant),
  }
}

/// Weights of the first two calibrations for `white`, linear in inverse temperature
fn weights<'a>(slots: &'a [CalibrationSlot<'a>], white: [f32; 2]) -> Vec<(&'a CalibrationSlot<'a>, f32)> {
  let mut pair: Vec<_> = slots.iter().take(2).map(|slot| (slot, slot_temperature(slot))).collect();
  pair.sort_by(|a, b| a.1.total_cmp(&b.1));
  match pair[..] {
    [(low, t1), (high, t2)] if t1 > 0.0 && t1 < t2 => {
      let g = ((1.0 / xy_temperature(white) - 1.0 / t2) / (1.0 / t1 - 1.0 / t2)).clamp(0.0, 1.0);
      vec![(low, g), (high, 1.0 - g)]
    }
    _ => slots.first().map(|slot| (slot, 1.0)).into_iter().collect(),
  }
}

/// Interpolated XYZtoCamera (AB * CC * CM), AB * CC and ForwardMatrix for a white
struct Calibration<'a, const N: usize> {
  xyz_to_camera: [[f32; 3]; N],
  abcc: [[f32; N]; N],
  forward_matrix: Option<[[f32; N]; 3]>,
  weights: Vec<(&'a CalibrationSlot<'a>, f32)>,
}

fn add<const R: usize, const C: usize>(sum: &mut [[f32; C]; R], matrix: [[f32; C]; R], weight: f32) {
  sum.as_flattened_mut().iter_mut().zip(matrix.as_flattened()).for_each(|(s, m)| *s += m * weight);
}

fn calibration<'a, const N: usize>(slots: &'a [CalibrationSlot<'a>], analog_balance: &[f32; N], white: [f32; 2]) -> Option<Calibration<'a, N>> {
  let ab = diagonal(analog_balance);
  let mut c = Calibration {
    xyz_to_camera: [[0.0; 3]; N],
    abcc: [[0.0; N]; N],
    forward_matrix: Some([[0.0; N]; 3]),
    weights: weights(slots, white),
  };
  for (slot, weight) in &c.weights {
    let cc = slot.camera_calibration.and_then(|m| transform_1d::<N, N>(m)).unwrap_or(identity());
    // Scaled so that D50 maps to a largest camera value of 1.0, like the DNG SDK
    let cm = transform_1d::<N, 3>(slot.color_matrix)?;
    let max = multiply_vector(&cm, &CIE_1931_TRISTIMULUS_D50).into_iter().fold(f32::MIN, f32::max);
    let scale = if (0.99..=1.01).contains(&max) { 1.0 } else { 1.0 / max };
    add(&mut c.xyz_to_camera, multiply(&ab, &multiply(&cc, &cm)), weight * scale);
    add(&mut c.abcc, cc, *weight);
    // Rows scaled so that the camera white maps to D50
    c.forward_matrix = c
      .forward_matrix
      .zip(slot.forward_matrix.and_then(|m| transform_1d::<3, N>(m)))
      .map(|(mut sum, fm)| {
        add(
          &mut sum,
          std::array::from_fn(|row| fm[row].map(|v| v * CIE_1931_TRISTIMULUS_D50[row] / fm[row].iter().sum::<f32>())),
          *weight,
        );
        sum
      });
  }
  c.abcc = multiply(&ab, &c.abcc);
  Some(c)
}

/// White x-y chromaticity of the camera `neutral`, iterated as the interpolation depends on it
pub fn neutral_to_xy<const N: usize>(slots: &[CalibrationSlot<'_>], analog_balance: &[f32; N], neutral: &[f32; N]) -> Option<[f32; 2]> {
  let mut white = CIE_1931_WHITE_POINT_D50.into();
  for _ in 0..30 {
    let [x, y, z] = multiply_vector(&pseudo_inverse(calibration(slots, analog_balance, white)?.xyz_to_camera), neutral);
    let next = [x / (x + y + z), y / (x + y + z)];
    let converged = (next[0] - white[0]).abs() + (next[1] - white[1]).abs() < 1e-7;
    white = next;
    if converged {
      break;
    }
  }
  Some(white)
}

/// Camera neutral of the x-y chromaticity `white`
pub fn xy_to_neutral<const N: usize>(slots: &[CalibrationSlot<'_>], analog_balance: &[f32; N], white: [f32; 2]) -> Option<[f32; N]> {
  let calibration = calibration(slots, analog_balance, white)?;
  (white[1] > 0.0).then(|| multiply_vector(&calibration.xyz_to_camera, &xy_to_XYZ(white[0], white[1])))
}

/// Map of white balanced camera values (divided by `neutral`) to XYZ D50, and the ProfileHueSatMap for the white
pub fn camera_to_xyz_d50<const N: usize>(
  slots: &[CalibrationSlot<'_>],
  analog_balance: &[f32; N],
  neutral: &[f32; N],
) -> Option<([[f32; N]; 3], Option<HueSatMap>)> {
  let white = neutral_to_xy(slots, analog_balance, neutral)?;
  let c = calibration(slots, analog_balance, white)?;
  // FM * D * Inverse(AB * CC), D white balances the reference neutral
  let forward = c.forward_matrix.and_then(|fm| {
    let abcc_inv = invert(&c.abcc)?;
    let reference_neutral = multiply_vector(&abcc_inv, neutral);
    finite(multiply(&fm, &multiply(&diagonal(&reference_neutral.map(|v| 1.0 / v)), &abcc_inv)))
  });
  if c.forward_matrix.is_some() && forward.is_none() {
    log::warn!("Invalid ForwardMatrix result for camera neutral {:?}, using ColorMatrix", neutral);
  }
  let camera_to_xyz = match forward {
    Some(camera_to_xyz) => camera_to_xyz,
    // CA * Inverse(XYZtoCamera), CA adapts the white to D50
    None if white[1] > 0.0 => {
      let xyz = multiply(
        &bradford_adaption_xyz(&xy_to_XYZ(white[0], white[1]), &CIE_1931_TRISTIMULUS_D50),
        &pseudo_inverse(c.xyz_to_camera),
      );
      let luminance = multiply_vector(&xyz, neutral)[1];
      xyz.map(|row| row.map(|v| v / luminance))
    }
    None => return None,
  };
  let matrix = multiply(&camera_to_xyz, &diagonal(neutral));
  let profile = c.weights.first()?.0.profile;
  let tables: Vec<(&[f32], f32)> = c.weights.iter().filter_map(|(slot, w)| Some((slot.hue_sat_map_data?, *w))).collect();
  let hue_sat_map = match tables[..] {
    [(a, wa), (b, wb)] if a.len() == b.len() => Some(a.iter().zip(b).map(|(x, y)| x * wa + y * wb).collect()),
    [(a, _), ..] => Some(a.to_vec()),
    [] => None,
  }
  .and_then(|data: Vec<f32>| HueSatMap::new(profile.hue_sat_map_dims?, &data, profile.hue_sat_map_encoding));
  finite(matrix).map(|matrix| (matrix, hue_sat_map))
}

fn finite<const R: usize, const C: usize>(matrix: [[f32; C]; R]) -> Option<[[f32; C]; R]> {
  matrix.as_flattened().iter().all(|v| v.is_finite()).then_some(matrix)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::camera_profile::{CameraCalibration, CameraProfile};

  /// DNG tags (matrices row major), with the white and CameraToPCS of the DNG SDK 1.7.1
  struct Case {
    illuminants: [Illuminant; 2],
    color_matrices: [[f32; 9]; 2],
    forward_matrices: Option<[[f32; 9]; 2]>,
    calibrations: Option<[[f32; 9]; 2]>,
    neutral: [f32; 3],
    white: [f32; 2],
    camera_to_pcs: [f32; 9],
  }

  #[test]
  fn camera_to_xyz_d50_as_dng_sdk() {
    let cases = [
      // Leica SL2: A and D50, white above 5000 K
      Case {
        illuminants: [Illuminant::A, Illuminant::D50],
        color_matrices: [
          [1.2587, -0.5232, -0.1496, -0.361, 1.0841, 0.0277, -0.0911, 0.1674, 0.207],
          [0.8389, -0.3198, -0.1019, -0.3834, 1.0222, 0.0661, -0.1122, 0.19, 0.3415],
        ],
        forward_matrices: None,
        calibrations: None,
        neutral: [0.5526174, 1.0, 0.589183],
        white: [0.32767, 0.33667],
        camera_to_pcs: [1.02411, 0.291759, 0.180923, 0.377491, 0.832909, -0.070465, 0.100615, -0.296541, 1.809361],
      },
      // Canon EOS R5 Mark II, Adobe Standard: between A and D65
      Case {
        illuminants: [Illuminant::A, Illuminant::D65],
        color_matrices: [
          [1.126, -0.5701, 0.0384, -0.3524, 1.0833, 0.311, -0.0024, 0.0612, 0.7273],
          [0.9396, -0.2597, -0.1207, -0.4408, 1.2296, 0.2369, -0.0505, 0.1575, 0.6077],
        ],
        forward_matrices: Some([
          [0.4645, 0.3554, 0.1445, 0.2073, 0.7476, 0.0451, 0.0639, 0.0014, 0.7598],
          [0.4781, 0.2675, 0.2187, 0.2657, 0.6645, 0.0698, 0.1117, 0.0012, 0.7122],
        ]),
        calibrations: None,
        neutral: [0.51664, 1.0, 0.6376],
        white: [0.33595, 0.35431],
        camera_to_pcs: [0.921021, 0.282057, 0.323717, 0.495554, 0.678269, 0.103054, 0.200875, 0.001233, 1.129378],
      },
      // Xiaomi M2010J19CG: unnormalized ColorMatrix and ForwardMatrix, CameraCalibration per slot
      Case {
        illuminants: [Illuminant::D65, Illuminant::A],
        color_matrices: [
          [0.671875, 0.015625, -0.1171875, -0.4453125, 1.3671875, 0.046875, -0.2109375, 0.5703125, 0.328125],
          [0.9140625, -0.078125, -0.1640625, -0.5625, 1.5546875, 0.1640625, -0.1328125, 0.3671875, 0.609375],
        ],
        forward_matrices: Some([[0.8359375, -0.1796875, 0.3125, 0.2734375, 0.7109375, 0.015625, 0.046875, -1.0390625, 1.8203125]; 2]),
        calibrations: Some([
          [0.59375, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.6328125],
          [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
        ]),
        neutral: [0.5517578, 1.0, 0.64746094],
        white: [0.34719, 0.28986],
        camera_to_pcs: [1.508088, -0.178883, 0.48046, 0.495557, 0.710971, 0.024097, 0.084694, -1.035341, 2.801274],
      },
    ];
    let slots = |matrices: Option<[[f32; 9]; 2]>| [0, 1, 2].map(|i| matrices.and_then(|m| m.get(i).map(|m| m.to_vec())));
    for case in cases {
      let profile = CameraProfile {
        calibration_illuminant: [Some(case.illuminants[0]), Some(case.illuminants[1]), None],
        color_matrix: slots(Some(case.color_matrices)),
        forward_matrix: slots(case.forward_matrices),
        ..Default::default()
      };
      let calibration = CameraCalibration {
        matrices: slots(case.calibrations),
        signature: None,
      };
      let slots = profile.unpack(Some(&calibration));
      let white = neutral_to_xy(&slots, &[1.0; 3], &case.neutral).unwrap();
      assert!(
        (white[0] - case.white[0]).abs() < 1e-4 && (white[1] - case.white[1]).abs() < 1e-4,
        "{:?}",
        white
      );
      let (matrix, _) = camera_to_xyz_d50(&slots, &[1.0; 3], &case.neutral).unwrap();
      for (i, v) in matrix.as_flattened().iter().enumerate() {
        let expected = case.camera_to_pcs[i] * case.neutral[i % 3];
        assert!((v - expected).abs() < 1e-3, "{:?} != {:?}", matrix, case.camera_to_pcs);
      }
    }
  }

  const COLOR_MATRIX_A: [f32; 9] = [1.126, -0.5701, 0.0384, -0.3524, 1.0833, 0.311, -0.0024, 0.0612, 0.7273];
  const COLOR_MATRIX_D65: [f32; 9] = [0.9396, -0.2597, -0.1207, -0.4408, 1.2296, 0.2369, -0.0505, 0.1575, 0.6077];

  #[test]
  fn hue_sat_map_of_the_white() {
    let profile = CameraProfile {
      calibration_illuminant: [Some(Illuminant::D65), Some(Illuminant::A), None],
      color_matrix: [Some(COLOR_MATRIX_D65.to_vec()), Some(COLOR_MATRIX_A.to_vec()), None],
      hue_sat_map_dims: Some([2, 2, 1]),
      hue_sat_map_data: [Some([0.0, 1.0, 1.0].repeat(4)), Some([60.0, 1.0, 1.0].repeat(4)), None],
      ..Default::default()
    };
    let slots = profile.unpack(None);
    let red = |white: [f32; 2]| {
      let neutral = xy_to_neutral(&slots, &[1.0; 3], white).unwrap();
      camera_to_xyz_d50(&slots, &[1.0; 3], &neutral).unwrap().1.unwrap().apply([1.0, 0.0, 0.0], false)
    };
    for (white, weight_a) in [([0.5, 0.41], 1.0), ([0.3805, 0.3768], 0.488), ([0.28, 0.29], 0.0)] {
      let [r, g, b] = red(white);
      assert!(
        (r - 1.0).abs() < 1e-5 && (g - weight_a).abs() < 1e-3 && b.abs() < 1e-5,
        "{:?} at {:?}",
        [r, g, b],
        white
      );
    }
  }

  #[test]
  fn color_matrix_without_valid_forward_matrix() {
    let profile = |forward_matrix: Option<Vec<f32>>| CameraProfile {
      calibration_illuminant: [Some(Illuminant::D65), None, None],
      color_matrix: [Some(COLOR_MATRIX_D65.to_vec()), None, None],
      forward_matrix: [forward_matrix, None, None],
      ..Default::default()
    };
    let camera_to_xyz = |profile: CameraProfile| camera_to_xyz_d50(&profile.unpack(None), &[1.0; 3], &[0.5, 1.0, 0.6]).map(|(matrix, _)| matrix);
    let zero_row = profile(Some(vec![0.5, -0.5, 0.0, 0.2, 0.7, 0.1, 0.0, 0.0, 0.8]));
    assert!(camera_to_xyz(profile(None)).is_some());
    assert_eq!(camera_to_xyz(zero_row), camera_to_xyz(profile(None)));
  }
}
