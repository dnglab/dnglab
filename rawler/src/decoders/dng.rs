use crate::RawImage;
use crate::bits::Endian;
use crate::camera_profile::CameraProfile;
use crate::cfa::*;
use crate::decoders::makernotes::VirtualMakernotes;
use crate::decoders::*;
use crate::dng::camera_profile_tags::{
  read_camera_calibration, read_camera_profile, read_extra_camera_profiles, read_gain_table_map_v1, read_string, srationals,
};
use crate::dng::digest::{self, Digest, PixelType, Samples};
use crate::dng::opcodes::OpcodeList;
use crate::dng::{DNG_READER_VERSION, DNG_VERSION_V1_1, DngVersionNumber};
use crate::formats::tiff::CompressionMethod;
use crate::formats::tiff::Entry;
use crate::formats::tiff::ExtractFromIFD;
use crate::formats::tiff::Rational;
use crate::formats::tiff::SampleFormat;
use crate::formats::tiff::Value;
use crate::formats::tiff::ifd::OffsetMode;
use crate::imgop::Dim2;
use crate::imgop::Point;
use crate::imgop::Rect;
use crate::imgop::blacklevel::{MAX_MASKED_AREAS, check_masked_areas};
use crate::imgop::calibration::xy_to_neutral;
use crate::mask::{MaskImage, SemanticMask};
use crate::pixarray::ImageView;
use crate::rawimage::ColorimetricReference;
use crate::tags::DngTag;
use crate::tags::TiffCommonTag;

#[derive(Debug, Clone)]
pub struct DngDecoder<'a> {
  rawloader: &'a RawLoader,
  tiff: GenericTiffReader,
}

impl<'a> DngDecoder<'a> {
  pub fn new(_file: &RawSource, tiff: GenericTiffReader, rawloader: &'a RawLoader) -> Result<DngDecoder<'a>> {
    let decoder = DngDecoder { tiff, rawloader };
    if let Some(backward_version) = decoder.dng_backward_version()
      && backward_version > DNG_READER_VERSION
    {
      log::warn!(
        "DNG file requires a reader for DNG version {}, but only {} is supported. Trying to decode anyway.",
        backward_version,
        DNG_READER_VERSION
      );
    }
    Ok(decoder)
  }

  /// DNGVersion of the file
  pub fn dng_version(&self) -> Option<DngVersionNumber> {
    Self::read_version(self.tiff.root_ifd(), DngTag::DNGVersion)
  }

  /// DNGBackwardVersion of the file, defaults to DNGVersion with the last two bytes set to zero
  pub fn dng_backward_version(&self) -> Option<DngVersionNumber> {
    Self::read_version(self.tiff.root_ifd(), DngTag::DNGBackwardVersion)
      .or_else(|| self.dng_version().map(|version| DngVersionNumber([version.major(), version.minor(), 0, 0])))
  }

  fn read_version(ifd: &IFD, tag: DngTag) -> Option<DngVersionNumber> {
    ifd
      .get_entry(tag)
      .filter(|entry| entry.count() == 4)
      .map(|entry| DngVersionNumber([0, 1, 2, 3].map(|i| entry.value.force_u8(i))))
  }

  /// The first SubIFD with a preview image (NewSubFileType 1)
  fn get_preview_ifd(&self) -> Option<&IFD> {
    self
      .tiff
      .root_ifd()
      .get_sub_ifd_all(TiffCommonTag::SubIFDs)?
      .iter()
      .find(|ifd| ifd.get_entry(TiffCommonTag::NewSubFileType).map(|entry| entry.force_u32(0)) == Some(1))
  }

  /// EXIF IFD of the file
  fn exif_ifd(&self) -> Option<&IFD> {
    self.tiff.root_ifd().get_sub_ifd_all(ExifTag::ExifOffset).and_then(|list| list.first())
  }

  /// Makernote of the EXIF IFD, parsed with absolute offsets
  fn exif_makernote(&self, file: &RawSource) -> Option<IFD> {
    let exif = self.exif_ifd()?;
    match exif.parse_makernote(&mut file.reader(), OffsetMode::Absolute, &[]) {
      Ok(makernote) => makernote,
      Err(err) => {
        log::warn!("Failed to parse the EXIF makernote of the DNG: {}", err);
        None
      }
    }
  }

  /// Makernote from the `MakN` record of an `Adobe` DNGPrivateData block:
  /// byte order of the original file, offset of the makernote in it and the
  /// makernote bytes.
  fn private_makernote(&self) -> Option<(Endian, u32, &[u8])> {
    let data = self.tiff.root_ifd().get_entry(DngTag::DNGPrivateData)?.value.get_data().ok()?;
    // Records follow the signature, each with a type, a big-endian size and the payload
    let mut records = data.strip_prefix(b"Adobe\0")?;
    while let (Some(typ), Some(size)) = (records.get(0..4), records.get(4..8)) {
      let size = u32::from_be_bytes(size.try_into().ok()?) as usize;
      let payload = records.get(8..8usize.checked_add(size)?)?;
      if typ == b"MakN" {
        let endian = match payload.get(0..2)? {
          b"II" => Endian::Little,
          b"MM" => Endian::Big,
          _ => return None,
        };
        let offset = u32::from_be_bytes(payload.get(2..6)?.try_into().ok()?);
        return Some((endian, offset, &payload[6..]));
      }
      records = &records[8 + size..];
    }
    None
  }
}

/// DNG format encapsulation for analyzer
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DngFormat {
  tiff: GenericTiffReader,
}

impl<'a> Decoder for DngDecoder<'a> {
  fn raw_image(&self, file: &RawSource, params: &RawDecodeParams, dummy: bool) -> Result<RawImage> {
    let raw = self.get_raw_ifd()?;
    let width = fetch_tiff_tag!(raw, TiffCommonTag::ImageWidth).force_usize(0);
    let height = fetch_tiff_tag!(raw, TiffCommonTag::ImageLength).force_usize(0);
    let cpp = fetch_tiff_tag!(raw, TiffCommonTag::SamplesPerPixel).force_usize(0);
    let bits = fetch_tiff_tag!(raw, TiffCommonTag::BitsPerSample).force_u32(0);
    if cpp == 0 {
      return Err(decoder_error!("DNG: raw image without samples per pixel"));
    }
    // The samples have up to 32 bits
    let samples = width
      .checked_mul(cpp)
      .ok_or_else(|| decoder_error!("DNG: image of {} samples per pixel overflows", cpp))?;
    image_bytes("DNG", samples, height, 32)?;
    let orientation = Orientation::from_tiff(self.tiff.root_ifd());
    // Raw IFDs use CFA (32803) or LinearRaw (34892), BlackIsZero (1) is accepted for monochrome images
    let photometric_int = fetch_tiff_tag!(raw, TiffCommonTag::PhotometricInt).force_u32(0);
    if ![1, 32803, 34892].contains(&photometric_int) {
      return Err(decoder_error!("DNG: unsupported PhotometricInterpretation {} for raw image", photometric_int));
    }

    let mut cam = self.make_camera(raw, width, height, photometric_int)?;
    // If we know the camera, re-use the clean names
    // DNG files carry their own calibration data, so unsupported cameras qualify, too
    let known_cam = |mode| self.rawloader.known_camera_with_mode(self.tiff.root_ifd(), mode).ok().flatten();
    if let Some(known_cam) = known_cam("dng").or_else(|| known_cam("")).cloned() {
      cam.clean_make = known_cam.clean_make;
      cam.clean_model = known_cam.clean_model;
      cam.unique_camera_model = known_cam.unique_camera_model;
      cam.localized_camera_model = known_cam.localized_camera_model;
      cam.hints.extend_from_slice(&known_cam.hints);
      cam.params.extend(known_cam.params.iter().map(|(k, v)| (k.clone(), v.clone())));
    } else {
      log::debug!("DNG: camera {} / {} is not in the camera catalog", cam.make, cam.model);
      // panic!("Camera {} / {} is not in the camera catalog", cam.make, cam.model);
    }

    let blacklevel = self.get_blacklevels(raw, width, height)?;
    let blacklevel_missing = blacklevel.is_none();
    // Default WhiteLevel is 1.0 for floating point and 2^BitsPerSample-1 for integer data
    let whitelevel = match self.get_whitelevels(raw)? {
      Some(whitelevel) => whitelevel,
      None if SampleFormat::extract(raw)? == Some(SampleFormat::IEEEFP) => WhiteLevel::new(vec![1; cpp]),
      None if bits > 32 => return Err(decoder_error!("DNG: {} bits per sample without WhiteLevel are not supported", bits)),
      None => WhiteLevel::new_bits(bits, cpp),
    };
    let whitelevel = Some(whitelevel);

    let photometric = match photometric_int {
      1 => RawPhotometricInterpretation::BlackIsZero,
      32803 => RawPhotometricInterpretation::Cfa(CFAConfig {
        layout: self.get_cfa_layout(raw)?,
        ..CFAConfig::new_from_camera(&cam)
      }),
      34892 => RawPhotometricInterpretation::LinearRaw,
      _ => {
        return Err(decoder_error!("DNG: unsupported PhotometricInterpretation {} for raw image", photometric_int));
      }
    };

    // DNG versions before 1.1.0.0 use a deviating 16-bit lossless JPEG encoding
    let ljpeg_dng_bug = self.dng_version().is_some_and(|version| version < DNG_VERSION_V1_1);
    let raw_data = plain_image_from_ifd_ext(raw, file, ljpeg_dng_bug, dummy)?;
    let root = self.tiff.root_ifd();
    let mut camera_profiles: Vec<CameraProfile> = read_camera_profile(root).into_iter().collect();
    if !camera_profiles.is_empty() {
      camera_profiles.extend(read_extra_camera_profiles(&mut file.reader(), root));
    }
    // The white balance depends on the camera profile and calibration, it is set below
    let mut image = RawImage::new_with_data(
      cam,
      raw_data,
      width * cpp,
      height,
      cpp,
      [f32::NAN; 4],
      photometric,
      blacklevel,
      whitelevel,
      dummy,
    );
    image.orientation = orientation;
    // Integer samples with more than 16 bits are decoded to floats of the stored values
    image.long_integer = matches!(image.data, RawImageData::Float(_)) && SampleFormat::extract(raw)? != Some(SampleFormat::IEEEFP);
    // The masked areas are kept, the black level is that of the BlackLevel tags
    let active_area = image.active_area.unwrap_or_else(|| Rect::new(Point::zero(), Dim2::new(width, height)));
    image.blackareas = self.get_masked_areas(raw, Dim2::new(width, height), active_area);
    image.default_crop = self.get_default_crop(raw);
    image.default_user_crop = self.get_default_user_crop(raw);
    image.linearization_table = self.get_linearization_table(raw, &image.data)?;
    if blacklevel_missing && !dummy {
      self.measure_blacklevel(&mut image);
    }
    image.baseline_exposure = root.get_entry(DngTag::BaselineExposure).and_then(|entry| match &entry.value {
      Value::SRational(v) => v.first().copied(),
      // The DNG specification requires SRATIONAL, other types are only rounded to it
      value => value.get_f32(0).ok().flatten().map(|v| srationals(&[v])[0]),
    });
    // Masks are image data, they are skipped with the pixels
    if !dummy {
      image.transparency_mask = self.read_transparency_mask(file, Dim2::new(width, height));
      image.semantic_masks = self.read_semantic_masks(file);
      if params.verify_digest {
        match self.check_raw_image_digest(file, raw, &image, Dim2::new(width, height), cpp) {
          Some(true) => log::debug!("DNG: the raw image digest matches the raw image data"),
          Some(false) => {
            return Err(decoder_error!(
              "DNG: the raw image digest doesn't match the raw image data, the file may be damaged"
            ));
          }
          None => log::debug!("DNG: the raw image digest is not verified"),
        }
      }
    }
    if let Some(planes) = camera_profiles.first().and_then(CameraProfile::color_planes) {
      image.camera_calibration = read_camera_calibration(root, planes);
      image.analog_balance = root
        .get_entry(DngTag::AnalogBalance)
        .and_then(|entry| {
          (0..entry.count() as usize)
            .map(|i| entry.value.get_f32(i).ok().flatten())
            .collect::<Option<Vec<f32>>>()
        })
        .filter(|balance| {
          let valid = balance.len() == planes;
          if !valid {
            log::warn!("AnalogBalance has {} values, expected {}", balance.len(), planes);
          }
          valid
        });
    }
    image.camera_profiles = camera_profiles;
    image.as_shot_profile_name = read_string(root, DngTag::AsShotProfileName);
    image.gain_table_map = read_gain_table_map_v1(raw);
    image.colorimetric_reference = read_colorimetric_reference(root);
    image.wb_coeffs = self.get_wb(&image)?;

    // Opcode extraction

    if let Some(data) = raw.get_entry(DngTag::OpcodeList1).and_then(|entry| entry.value.get_data().ok()) {
      let opcodes = OpcodeList::parse(data)?;
      log::debug!("OpcodeList1: {:?}", opcodes);
      image.dng_opcodes_1 = Some(opcodes);
    }

    if let Some(data) = raw.get_entry(DngTag::OpcodeList2).and_then(|entry| entry.value.get_data().ok()) {
      let opcodes = OpcodeList::parse(data)?;
      log::debug!("OpcodeList2: {:?}", opcodes);
      image.dng_opcodes_2 = Some(opcodes);
    }

    if let Some(data) = raw.get_entry(DngTag::OpcodeList3).and_then(|entry| entry.value.get_data().ok()) {
      let opcodes = OpcodeList::parse(data)?;
      log::debug!("OpcodeList3: {:?}", opcodes);
      image.dng_opcodes_3 = Some(opcodes);
    }

    Ok(image)
  }

  fn check_supported(&self) -> Result<()> {
    // DNG files carry their own calibration data
    Ok(())
  }

  fn format_dump(&self) -> FormatDump {
    FormatDump::Dng(DngFormat { tiff: self.tiff.clone() })
  }

  fn raw_metadata(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<RawMetadata> {
    let raw = self.get_raw_ifd()?;
    let width = fetch_tiff_tag!(raw, TiffCommonTag::ImageWidth).force_usize(0);
    let height = fetch_tiff_tag!(raw, TiffCommonTag::ImageLength).force_usize(0);
    let photometric_int = fetch_tiff_tag!(raw, TiffCommonTag::PhotometricInt).force_u32(0);
    let mut cam = self.make_camera(raw, width, height, photometric_int)?;
    // If we know the camera, re-use the clean names
    if let Some(known_cam) = self.rawloader.known_camera_with_mode(self.tiff.root_ifd(), "").ok().flatten() {
      cam.clean_make = known_cam.clean_make.clone();
      cam.clean_model = known_cam.clean_model.clone();
    }
    let exif = Exif::new(self.tiff.root_ifd())?;
    let mdata = RawMetadata::new(&cam, exif);
    Ok(mdata)
  }

  fn thumbnail_image(&self, file: &RawSource, _params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if let Some(thumb_ifd) = Some(self.tiff.root_ifd()).filter(|ifd| ifd.get_entry(TiffCommonTag::NewSubFileType).map(|entry| entry.force_u16(0)) == Some(1)) {
      Ok(Some(dynamic_image_from_ifd(thumb_ifd, file)?))
    } else {
      Ok(None)
    }
  }

  fn preview_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if params.image_index != 0 {
      return Ok(None);
    }
    if let Some(preview_ifd) = self.get_preview_ifd() {
      return Ok(Some(dynamic_image_from_ifd(preview_ifd, file)?));
    }
    Ok(None)
  }

  fn ifd(&self, file: &RawSource, _params: &RawDecodeParams, wk_ifd: WellKnownIFD) -> Result<Option<Arc<IFD>>> {
    Ok(match wk_ifd {
      WellKnownIFD::Root | WellKnownIFD::Exif | WellKnownIFD::ExifGps => tiff_ifd(self.tiff.root_ifd(), wk_ifd),
      WellKnownIFD::Raw => Some(Arc::new(self.get_raw_ifd()?.clone())),
      WellKnownIFD::Preview => self.get_preview_ifd().cloned().map(Arc::new),
      WellKnownIFD::VirtualDngRawTags => {
        let mut ifd = IFD::default();
        // OpcodeList1-3 are returned as stored. DNG conversion writes them from
        // RawImage instead, as they may have been applied to the image data.
        IFD::copy_tag(&mut ifd, self.get_raw_ifd()?, DngTag::OpcodeList1);
        IFD::copy_tag(&mut ifd, self.get_raw_ifd()?, DngTag::OpcodeList2);
        IFD::copy_tag(&mut ifd, self.get_raw_ifd()?, DngTag::OpcodeList3);
        IFD::copy_tag(&mut ifd, self.get_raw_ifd()?, DngTag::NoiseProfile);
        IFD::copy_tag(&mut ifd, self.get_raw_ifd()?, DngTag::BayerGreenSplit);
        IFD::copy_tag(&mut ifd, self.get_raw_ifd()?, DngTag::ChromaBlurRadius);
        IFD::copy_tag(&mut ifd, self.get_raw_ifd()?, DngTag::AntiAliasStrength);
        IFD::copy_tag(&mut ifd, self.get_raw_ifd()?, DngTag::NoiseReductionApplied);
        // ProfileGainTableMap is written from RawImage
        Some(Arc::new(ifd))
      }
      WellKnownIFD::VirtualDngRootTags => {
        // Camera profiles, CameraCalibration, AnalogBalance, AsShotProfileName
        // and BaselineExposure are written from RawImage.
        let mut ifd = IFD::default();
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::DNGPrivateData);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::MakerNoteSafety);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::BaselineNoise);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::BaselineSharpness);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::LinearResponseLimit);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::ShadowScale);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::CameraSerialNumber);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::AsShotICCProfile);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::AsShotPreProfileMatrix);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::CurrentICCProfile);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::CurrentPreProfileMatrix);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::DepthFormat);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::DepthNear);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::DepthFar);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::DepthUnits);
        IFD::copy_tag(&mut ifd, self.tiff.root_ifd(), DngTag::DepthMeasureType);
        Some(Arc::new(ifd))
      }
      WellKnownIFD::Makernote => self.exif_makernote(file).map(Arc::new),
      WellKnownIFD::VirtualMakernotes => {
        let mut container = VirtualMakernotes::new(self.format_hint());
        if self.exif_ifd().is_some_and(|exif| exif.has_entry(ExifTag::MakerNotes)) {
          container.add_exif_makernote(self.exif_ifd(), self.exif_makernote(file).as_ref());
        } else if let Some((endian, offset, makernote)) = self.private_makernote() {
          // The offsets in the makernote refer to the original file, it is not parsed
          container.add_makernote(endian, Some(offset), makernote.to_vec(), None);
        }
        container.build().map(Arc::new)
      }
    })
  }

  fn format_hint(&self) -> FormatHint {
    FormatHint::DNG
  }
}

impl<'a> DngDecoder<'a> {
  fn get_raw_ifd(&self) -> Result<&IFD> {
    let ifds = self
      .tiff
      .find_ifds_with_tag(TiffCommonTag::Compression)
      .into_iter()
      .filter(|ifd| {
        let compression = (**ifd)
          .get_entry(TiffCommonTag::Compression)
          .expect("This IFD must contains this tag")
          .force_u32(0);
        // The main raw image has NewSubFileType 0. Other values are previews (1),
        // transparency masks (4), depth maps (8), enhanced images (16) etc.
        let subfile_type = (**ifd).get_entry(TiffCommonTag::NewSubFileType).map(|e| e.force_u32(0)).unwrap_or(0);
        subfile_type == 0 && (compression == 7 || compression == 8 || compression == 9 || compression == 1 || compression == 0x884c || compression == 52546)
      })
      .collect::<Vec<&IFD>>();
    if let Some(first) = ifds.first() {
      Ok(first)
    } else {
      Err(decoder_error!("TODO: Unsupported DNG compression"))
    }
  }

  /// IFDs with image data and NewSubFileType `subfile_type`
  fn subfile_ifds(&self, subfile_type: u32) -> Vec<&IFD> {
    self
      .tiff
      .find_ifds_with_tag(TiffCommonTag::Compression)
      .into_iter()
      .filter(|ifd| ifd.get_entry(TiffCommonTag::NewSubFileType).map(|e| e.force_u32(0)) == Some(subfile_type))
      .collect()
  }

  /// Check the NewRawImageDigest, or the RawImageDigest if there is none, of
  /// the raw image data of `image` with `dim` pixels of `cpp` samples. Returns
  /// whether it matches, or `None` if there is no digest tag or the digest
  /// can't be computed. A digest of all zeros counts as no digest.
  fn check_raw_image_digest(&self, file: &RawSource, raw: &IFD, image: &RawImage, dim: Dim2, cpp: usize) -> Option<bool> {
    let stored = |tag: DngTag| {
      self
        .tiff
        .root_ifd()
        .get_entry(tag)
        .and_then(|entry| entry.value.get_data().ok())
        .and_then(|data| Digest::try_from(data).ok())
        // GoPro writes a NewRawImageDigest of all zeros
        .filter(|digest| digest.iter().any(|&b| b != 0))
        .map(|digest| (tag, digest))
    };
    let (tag, expected) = stored(DngTag::NewRawImageDigest).or_else(|| stored(DngTag::RawImageDigest))?;
    let new = tag == DngTag::NewRawImageDigest;
    let digest = self
      .raw_image_digest(file, raw, image, dim, cpp, new)
      .map_err(|err| log::warn!("DNG: can't verify {:?}: {}", tag, err))
      .ok()??;
    // Lightroom 1.4 corrupted the first bytes of RawImageDigest
    if digest != expected && !new && (digest[4..] == expected[4..] || expected[..4] == [8, 0, 0, 0]) {
      log::debug!("DNG: {:?} has the defect of Lightroom 1.4, it is not checked", tag);
      return Some(true);
    }
    Some(digest == expected)
  }

  /// Digest of the raw image data for NewRawImageDigest if `new`, otherwise
  /// for RawImageDigest. Returns `None` if it can't be computed.
  fn raw_image_digest(&self, file: &RawSource, raw: &IFD, image: &RawImage, dim: Dim2, cpp: usize, new: bool) -> Result<Option<Digest>> {
    let lossy = |ifd: &IFD| {
      CompressionMethod::extract(ifd)
        .ok()
        .flatten()
        .is_some_and(|compression| matches!(compression, CompressionMethod::LossyJPEG | CompressionMethod::JPEGXL))
    };
    // Lossy JPEG and JPEG XL data are covered by the compressed tiles
    if lossy(raw) {
      let tiles = match raw.data_mode()? {
        DataMode::Strips => raw.strip_data(file)?.0,
        DataMode::Tiles => raw.tile_data(file)?,
      };
      let tables = raw.get_entry(ExifTag::JPEGTables).and_then(|entry| entry.value.get_data().ok());
      return Ok(Some(digest::lossy_digest(tiles.into_iter(), tables)));
    }
    let mask = match (self.subfile_ifds(4).first(), &image.transparency_mask) {
      (None, _) => None,
      (Some(ifd), _) if lossy(ifd) => {
        log::debug!("DNG: the transparency mask is lossy compressed, the raw image digest is not verified");
        return Ok(None);
      }
      (Some(_), None) => {
        log::debug!("DNG: the transparency mask is ignored, the raw image digest is not verified");
        return Ok(None);
      }
      (Some(_), Some(mask)) => {
        let float = matches!(mask.data, RawImageData::Float(_));
        let samples = Samples::new(&mask.data, mask.width, mask.height, 1).ok_or_else(|| decoder_error!("transparency mask doesn't match its size"))?;
        Some(digest::tiled_digest(&samples, PixelType::of_stored(float, mask.bps)))
      }
    };
    let float = SampleFormat::extract(raw)? == Some(SampleFormat::IEEEFP);
    let bits = fetch_tiff_tag!(raw, TiffCommonTag::BitsPerSample).force_u32(0);
    // Integer samples above 16 bits are decoded as f32, which is exact up to 24 bits
    if !float && bits > 24 {
      log::debug!("DNG: raw image digest of {} bit integer data is not verified", bits);
      return Ok(None);
    }
    let samples = Samples::new(&image.data, dim.w, dim.h, cpp).ok_or_else(|| decoder_error!("raw image data doesn't match its size"))?;
    if !new && !float && mask.is_none() {
      return Ok(Some(digest::legacy_digest(&samples, PixelType::of_stored(false, bits))));
    }
    let linearization_entries = image.linearization_table.as_ref().map(|table| table.len());
    let digest = digest::tiled_digest(&samples, PixelType::of_stored_tiled(float, bits, linearization_entries));
    Ok(Some(match mask {
      Some(mask) => digest::combine(&[digest, mask]),
      None => digest,
    }))
  }

  /// Transparency mask (NewSubFileType 4) of a raw image of `dim` pixels. It
  /// is ignored with a warning if it can't be read or doesn't match the raw image.
  fn read_transparency_mask(&self, file: &RawSource, dim: Dim2) -> Option<MaskImage> {
    let ifd = self.subfile_ifds(4).into_iter().next()?;
    let mask = read_mask_image(ifd, file, PhotometricInterpretation::TransparencyMask)
      .and_then(|mask| {
        if mask.dim() == dim {
          Ok(mask)
        } else {
          Err(decoder_error!(
            "it has {}x{} pixels, the raw image {}x{}",
            mask.width,
            mask.height,
            dim.w,
            dim.h
          ))
        }
      })
      .map_err(|err| log::warn!("DNG: transparency mask is ignored: {}", err))
      .ok()?;
    log::debug!("DNG: transparency mask of {}x{} pixels, {} bits", mask.width, mask.height, mask.bps);
    Some(mask)
  }

  /// Semantic masks (NewSubFileType 65540). Masks that can't be read are
  /// ignored with a warning.
  fn read_semantic_masks(&self, file: &RawSource) -> Vec<SemanticMask> {
    self
      .subfile_ifds(0x10004)
      .into_iter()
      .filter_map(|ifd| {
        let result = read_mask_image(ifd, file, PhotometricInterpretation::PhotometricMask).and_then(|image| {
          let name = read_string(ifd, DngTag::SemanticName).ok_or_else(|| RawlerError::decoder_failed("SemanticName is missing"))?;
          let instance_id = read_string(ifd, DngTag::SemanticInstanceID);
          let sub_area = ifd.get_entry(DngTag::MaskSubArea).and_then(|entry| {
            let area: [u32; 4] = std::array::from_fn(|i| entry.force_u32(i));
            // [top, left, full width, full height]
            let valid = entry.count() == 4 && area[0] as usize + image.height <= area[3] as usize && area[1] as usize + image.width <= area[2] as usize;
            if !valid {
              log::warn!("DNG: MaskSubArea {:?} of semantic mask '{}' is invalid and ignored", area, name);
            }
            valid.then_some(area)
          });
          Ok(SemanticMask {
            name,
            instance_id,
            sub_area,
            image,
          })
        });
        result.map_err(|err| log::warn!("DNG: semantic mask is ignored: {}", err)).ok()
      })
      .inspect(|mask| log::debug!("DNG: semantic mask '{}' of {}x{} pixels", mask.name, mask.image.width, mask.image.height))
      .collect()
  }

  fn make_camera(&self, raw: &IFD, width: usize, height: usize, photometric_int: u32) -> Result<Camera> {
    let mode = String::from("dng");

    let make = self
      .tiff
      .root_ifd()
      .get_entry(TiffCommonTag::Make)
      .and_then(|x| x.as_string())
      .cloned()
      .unwrap_or_default();
    let model = self
      .tiff
      .root_ifd()
      .get_entry(TiffCommonTag::Model)
      .and_then(|x| x.as_string())
      .cloned()
      .unwrap_or_default();

    let active_area = self.get_active_area(raw, width, height);
    // The DefaultCrop is relative to the ActiveArea
    let crop_area = self.get_default_crop(raw).and_then(|crop| {
      let [left, top, ..] = active_area.unwrap_or_default();
      let bounds = Dim2::new(width.saturating_sub(left), height.saturating_sub(top));
      let offsets = crop
        .rect(bounds)
        .and_then(|rect| Rect::new(Point::new(rect.p.x + left, rect.p.y + top), rect.d).as_ltrb_offsets(width, height));
      if offsets.is_none() {
        log::warn!("DNG: DefaultCrop {:?} doesn't fit the image of {}x{} pixels, ignoring it", crop, width, height);
      }
      offsets
    });

    // Only CFA images have a CFA pattern
    let cfa = if photometric_int == 32803 { self.get_cfa(raw)? } else { CFA::default() };
    let plane_color = if photometric_int == 32803 {
      self.get_plane_color(raw)
    } else {
      PlaneColor::default()
    };
    // Matrices of the primary camera profile by illuminant
    let mut color_matrix = HashMap::new();
    let mut reduction_matrix = HashMap::new();
    if let Some(profile) = read_camera_profile(self.tiff.root_ifd()) {
      for slot in profile.slots() {
        let illuminant = profile.illuminant(slot);
        if let Some(matrix) = &profile.color_matrix[slot] {
          color_matrix.entry(illuminant).or_insert_with(|| matrix.clone());
        }
        if let Some(matrix) = &profile.reduction_matrix[slot] {
          reduction_matrix.entry(illuminant).or_insert_with(|| matrix.clone());
        }
      }
    }
    // A LinearizationTable is not applied while decoding, so the
    // image data keeps the stored bit depth.
    let real_bps = raw.get_entry(TiffCommonTag::BitsPerSample).map(|v| v.force_usize(0)).unwrap_or(16);
    let default_scale = match raw.get_entry(DngTag::DefaultScale).map(|entry| &entry.value) {
      Some(Value::Rational(scale)) if scale.len() == 2 => DefaultScale([[scale[0].n, scale[0].d], [scale[1].n, scale[1].d]]),
      _ => DefaultScale::default(),
    };
    let best_quality_scale = match raw.get_entry(DngTag::BestQualityScale).map(|entry| &entry.value) {
      Some(Value::Rational(scale)) if scale.len() == 1 => BestQualityScale([scale[0].n, scale[0].d]),
      _ => BestQualityScale::default(),
    };

    Ok(Camera {
      clean_make: make.clone(),
      clean_model: model.clone(),
      // Kept for cameras that are not in the catalog
      unique_camera_model: read_string(self.tiff.root_ifd(), DngTag::UniqueCameraModel),
      localized_camera_model: read_string(self.tiff.root_ifd(), DngTag::LocalizedCameraModel),
      make,
      model,
      mode,
      whitelevel: None,
      blacklevel: None,
      blackareah: None,
      blackareav: None,
      color_matrix,
      reduction_matrix,
      cfa,
      plane_color,
      active_area,
      crop_area,
      real_bps,
      default_scale,
      best_quality_scale,
      ..Default::default()
    })
  }

  fn get_wb(&self, image: &RawImage) -> Result<[f32; 4]> {
    // Output-referred data is already white balanced to the white of the PCS,
    // it has no white balance of its own
    if image.colorimetric_reference.is_output_referred() {
      return Ok([1.0; 4]);
    }
    if let Some(levels) = self.tiff.get_entry(DngTag::AsShotNeutral) {
      // One value per color plane (1, 3 or 4)
      let neutral: Vec<f32> = (0..(levels.count() as usize).min(4)).map(|i| levels.force_f32(i)).collect();
      if !neutral.iter().all(|level| level.is_finite() && *level > 0.0) {
        log::warn!("DNG: invalid AsShotNeutral {:?}, the white balance is unknown", neutral);
        return Ok([f32::NAN; 4]);
      }
      let mut wb = [f32::NAN; 4];
      for (coeff, level) in wb.iter_mut().zip(&neutral) {
        *coeff = 1.0 / level;
      }
      Ok(wb)
    } else if let Some(levels) = self.tiff.get_entry(DngTag::AsShotWhiteXY) {
      let slots = image
        .as_shot_camera_profile_index()
        .map(|index| image.calibration_slots(index))
        .unwrap_or_default();
      let analog_balance = image.analog_balance.as_deref().and_then(|balance| balance.try_into().ok()).unwrap_or([1.0; 3]);
      let [r, g, b] = xy_to_neutral(&slots, &analog_balance, [levels.force_f32(0), levels.force_f32(1)]).unwrap_or([f32::NAN; 3]);
      Ok([1.0 / r, 1.0 / g, 1.0 / b, f32::NAN])
    } else {
      Ok([f32::NAN, f32::NAN, f32::NAN, f32::NAN])
    }
  }

  /// Black levels of the raw IFD of an image of `width` x `height` pixels
  ///
  /// The pattern is relative to the ActiveArea in DNG files, it is rotated to
  /// start at the top-left sample of the image data. BlackLevelDeltaH and
  /// BlackLevelDeltaV stay relative to the ActiveArea.
  fn get_blacklevels(&self, raw: &IFD, width: usize, height: usize) -> Result<Option<BlackLevel>> {
    let cpp = raw.get_entry(TiffCommonTag::SamplesPerPixel).map(|entry| entry.force_usize(0)).unwrap_or(1);
    if let Some(entry) = raw.get_entry(TiffCommonTag::BlackLevels) {
      let levels: Vec<Rational> = match &entry.value {
        Value::Short(black) => black.iter().copied().map(Rational::from).collect(),
        Value::Long(black) => black.iter().copied().map(Rational::from).collect(),
        Value::Rational(black) => black.clone(),
        _ => return Err(decoder_error!("Unsupported BlackLevel type: {}", entry.value_type_name())),
      };
      let mut repeat = (1, 1);
      if let Some(Entry {
        value: Value::Short(value), ..
      }) = raw.get_entry(DngTag::BlackLevelRepeatDim)
      {
        if value.len() == 2 {
          repeat = (value[0] as usize, value[1] as usize);
        } else {
          // Pentax K-3 Mark III Monochrome is known to has invalid tag
          log::warn!("File has BlackLevelRepeatDim tag but with invalid length: {}", value.len());
        }
      }
      let (rows, cols) = repeat;
      if rows == 0 || cols == 0 || levels.len() != rows * cols * cpp {
        return Err(decoder_error!(
          "DNG: BlackLevel has {} values, expected {} for {}x{} pixels with {} samples",
          levels.len(),
          rows * cols * cpp,
          cols,
          rows,
          cpp
        ));
      }
      // Without ActiveArea, the whole image is active
      let [top, left, bottom, right] = self.get_active_area_borders(raw).unwrap_or([0, 0, height, width]);
      let delta = |tag: DngTag, count: usize| match raw.get_entry(tag).map(|entry| &entry.value) {
        Some(Value::SRational(deltas)) if deltas.len() == count => deltas.clone(),
        Some(value) => {
          log::warn!(
            "DNG: ignoring {:?} with {} values of type {}, expected {} SRATIONAL",
            tag,
            value.count(),
            value.value_type_name(),
            count
          );
          Vec::new()
        }
        None => Vec::new(),
      };
      let delta_h = delta(DngTag::BlackLevelDeltaH, right.saturating_sub(left));
      let delta_v = delta(DngTag::BlackLevelDeltaV, bottom.saturating_sub(top));
      let blacklevel = BlackLevel::new(&levels, cols, rows, cpp).with_deltas(delta_h, delta_v);
      Ok(Some(blacklevel.shift_pattern((cols - left % cols) % cols, (rows - top % rows) % rows)))
    } else {
      Ok(None)
    }
  }

  /// Without BlackLevel, measure the black level of integer data in its masked
  /// areas, as the DNG specification allows. The levels are those of the
  /// LinearizationTable, if any. Without masked areas that cover the whole
  /// pattern, the black level stays 0.
  fn measure_blacklevel(&self, image: &mut RawImage) {
    let RawImageData::Integer(samples) = &image.data else {
      return;
    };
    if image.blackareas.is_empty() {
      return;
    }
    let (pattern_width, pattern_height) = masked_area_pattern(&image.camera);
    let view = ImageView::new(samples, image.width, image.height, image.cpp);
    let Some(mut measured) = BlackLevel::from_masked_areas(view, &image.blackareas, pattern_width, pattern_height) else {
      log::debug!("DNG: BlackLevel is missing and the masked areas don't give one, it is 0");
      return;
    };
    if let Some(table) = image.linearization_table.as_deref().filter(|table| !table.is_empty()) {
      measured.levels.iter_mut().for_each(|level| {
        *level = Rational::new(table[(level.n as usize).min(table.len() - 1)] as u32, 1);
      });
    }
    log::debug!("DNG: BlackLevel is missing, measured {:?} in the masked areas", measured.levels);
    image.blacklevel = measured;
  }

  /// LinearizationTable of the raw IFD, it is only valid for integer data up to 16 bits
  fn get_linearization_table(&self, raw: &IFD, data: &RawImageData) -> Result<Option<Vec<u16>>> {
    match (raw.get_entry(DngTag::LinearizationTable).map(|entry| &entry.value), data) {
      (None, _) => Ok(None),
      (Some(Value::Short(table)), RawImageData::Integer(_)) => Ok(Some(table.clone()).filter(|table| !table.is_empty())),
      (Some(_), RawImageData::Float(_)) => {
        log::warn!("DNG: LinearizationTable is not allowed for floating point or >16 bit data, ignoring it");
        Ok(None)
      }
      (Some(value), _) => Err(decoder_error!("DNG: unsupported LinearizationTable type: {}", value.value_type_name())),
    }
  }

  fn get_whitelevels(&self, raw: &IFD) -> Result<Option<WhiteLevel>> {
    let cpp = fetch_tiff_tag!(raw, TiffCommonTag::SamplesPerPixel).force_usize(0);
    if let Some(levels) = raw.get_entry(TiffCommonTag::WhiteLevel) {
      let mut whitelevels = WhiteLevel((0..levels.count()).map(|i| levels.force_u32(i as usize)).collect());
      // Fixes a bug where only a single whitelevel value is given.
      if whitelevels.0.len() == 1 && cpp > 1 {
        whitelevels.0 = vec![whitelevels.0[0]; cpp];
      }
      return Ok(Some(whitelevels));
    }
    Ok(None)
  }

  fn get_cfa(&self, raw: &IFD) -> Result<CFA> {
    let pattern = fetch_tiff_tag!(raw, TiffCommonTag::CFAPattern);
    // CFARepeatPatternDim is required, without it the size is guessed from the number of values
    let dim = raw
      .get_entry(TiffCommonTag::CFARepeatPatternDim)
      .map(|dim| (dim.force_usize(0), dim.force_usize(1)));
    if dim.is_none() {
      log::warn!("DNG: CFARepeatPatternDim is missing, guessing the size of the CFAPattern");
    }
    let cfa = CFA::new_from_tag(pattern, dim).ok_or_else(|| match dim {
      Some((rows, cols)) => decoder_error!(
        "DNG: CFAPattern with {} values is invalid for CFARepeatPatternDim {}x{}",
        pattern.count(),
        rows,
        cols
      ),
      None => decoder_error!("DNG: CFAPattern with {} values is invalid", pattern.count()),
    })?;
    // If DNG has active area, we need to calulate back the CFA pattern,
    // because for DNG the CFAPattern is relative to ActiveArea and we
    // use (0, 0) as starting point: the pattern is rotated in the opposite
    // direction of the writer.
    if let Some(active_area) = self.get_active_area_borders(raw) {
      let top = active_area[0];
      let left = active_area[1];
      Ok(cfa.shift((cfa.width - left % cfa.width) % cfa.width, (cfa.height - top % cfa.height) % cfa.height))
    } else {
      Ok(cfa)
    }
  }

  /// CFALayout of the raw IFD relative to the top-left sample, like the
  /// pattern of [`Self::get_cfa`]. Defaults to a rectangular layout.
  fn get_cfa_layout(&self, raw: &IFD) -> Result<CFALayout> {
    let Some(entry) = raw.get_entry(DngTag::CFALayout) else {
      return Ok(CFALayout::Rectangular);
    };
    let value = entry.force_u16(0);
    let layout = CFALayout::try_from(value).map_err(|_| decoder_error!("DNG: CFALayout {} is invalid", value))?;
    Ok(match self.get_active_area_borders(raw) {
      Some([top, left, ..]) => layout.shift(left, top),
      None => layout,
    })
  }

  /// CFAPlaneColor of the raw IFD, defaults to red, green, blue
  fn get_plane_color(&self, raw: &IFD) -> PlaneColor {
    let Some(entry) = raw.get_entry(DngTag::CFAPlaneColor) else {
      return PlaneColor::default();
    };
    let colors: Option<Vec<CFAColor>> = (0..entry.count() as usize).map(|i| CFAColor::try_from(entry.force_u16(i) as u8).ok()).collect();
    match colors {
      Some(colors) if !colors.is_empty() => PlaneColor { colors },
      _ => {
        log::warn!("DNG: invalid CFAPlaneColor {:?}, using red, green, blue", entry.value);
        PlaneColor::default()
      }
    }
  }

  fn get_active_area_borders(&self, raw: &IFD) -> Option<[usize; 4]> {
    if let Some(crops) = raw.get_entry(DngTag::ActiveArea) {
      let rect = [crops.force_usize(0), crops.force_usize(1), crops.force_usize(2), crops.force_usize(3)];
      Some(rect)
    } else {
      // Ignore missing crops, at least some pentax DNGs don't have it
      None
    }
  }

  /// ActiveArea as offsets from each side (LTRB) of an image of `width` x
  /// `height` pixels, an area that doesn't fit is ignored with a warning
  fn get_active_area(&self, raw: &IFD, width: usize, height: usize) -> Option<[usize; 4]> {
    let rect = self.get_active_area_borders(raw)?;
    let offsets = Rect::new_with_dng(&rect).and_then(|area| area.as_ltrb_offsets(width, height));
    if offsets.is_none() {
      log::warn!("DNG: ActiveArea {:?} doesn't fit the image of {}x{} pixels, ignoring it", rect, width, height);
    }
    offsets
  }

  /// DefaultCropOrigin and DefaultCropSize of the raw IFD as stored, integers
  /// or rationals
  fn get_default_crop(&self, raw: &IFD) -> Option<DefaultCrop> {
    let values = |tag: DngTag| -> Option<[Rational; 2]> {
      let entry = raw.get_entry(tag)?;
      let value = |i: usize| match &entry.value {
        // A zero denominator is 0, as DNG readers read it (e.g. origin 0/0 of Xiaoyi cameras)
        Value::Rational(values) => values.get(i).map(|v| if v.d == 0 { Rational::new(0, 1) } else { *v }),
        value => value.get_u32(i).ok().flatten().map(|v| Rational::new(v, 1)),
      };
      let pair = value(0).zip(value(1)).map(|(a, b)| [a, b]);
      if pair.is_none() {
        log::warn!("DNG: ignoring {:?} {:?}, expected 2 integers or rationals", tag, entry.value);
      }
      pair
    };
    Some(DefaultCrop {
      origin: values(DngTag::DefaultCropOrigin)?,
      size: values(DngTag::DefaultCropSize)?,
    })
  }

  /// DefaultUserCrop of the raw IFD: top, left, bottom and right relative to
  /// the default crop. An invalid crop is ignored.
  fn get_default_user_crop(&self, raw: &IFD) -> Option<[Rational; 4]> {
    let entry = raw.get_entry(DngTag::DefaultUserCrop)?;
    let crop = match &entry.value {
      Value::Rational(values) if values.len() == 4 && values.iter().all(|v| v.d != 0) => [values[0], values[1], values[2], values[3]],
      value => {
        log::warn!(
          "DNG: ignoring DefaultUserCrop with {} values of type {}, expected 4 RATIONAL",
          value.count(),
          value.value_type_name()
        );
        return None;
      }
    };
    let [top, left, bottom, right] = crop.map(|v| v.n as f64 / v.d as f64);
    if top < bottom && bottom <= 1.0 && left < right && right <= 1.0 {
      Some(crop)
    } else {
      log::warn!("DNG: ignoring DefaultUserCrop {:?}, it is not inside the default crop", crop);
      None
    }
  }

  /// MaskedAreas of the raw IFD of an image of `dim` pixels with the
  /// ActiveArea `active_area`
  ///
  /// The first [`MAX_MASKED_AREAS`] rectangles are used. Invalid areas are
  /// ignored, see [`check_masked_areas`].
  fn get_masked_areas(&self, raw: &IFD, dim: Dim2, active_area: Rect) -> Vec<Rect> {
    let Some(entry) = raw.get_entry(DngTag::MaskedAreas) else {
      return Vec::new();
    };
    let count = entry.count() as usize;
    if !matches!(entry.value, Value::Short(_) | Value::Long(_)) || !count.is_multiple_of(4) {
      log::warn!(
        "DNG: ignoring MaskedAreas with {} values of type {}, expected rectangles of 4 SHORT or LONG",
        count,
        entry.value_type_name()
      );
      return Vec::new();
    }
    if count / 4 > MAX_MASKED_AREAS {
      log::debug!("DNG: MaskedAreas has {} rectangles, using the first {}", count / 4, MAX_MASKED_AREAS);
    }
    let mut areas = Vec::new();
    for i in (0..count).step_by(4).take(MAX_MASKED_AREAS) {
      let [top, left, bottom, right] = [0, 1, 2, 3].map(|j| entry.force_usize(i + j));
      if top > bottom || left > right {
        log::warn!(
          "DNG: ignoring MaskedAreas, rectangle (t={}, l={}, b={}, r={}) is invalid",
          top,
          left,
          bottom,
          right
        );
        return Vec::new();
      }
      areas.push(Rect::new_with_points(Point::new(left, top), Point::new(right, bottom)));
    }
    if let Err(err) = check_masked_areas(&areas, dim, active_area) {
      log::warn!("DNG: ignoring MaskedAreas: {}", err);
      return Vec::new();
    }
    areas
  }
}

/// Pixel data of a mask IFD with the PhotometricInterpretation `photometric`
///
/// Integer masks of 8 or 16 bits and floating point masks are supported.
/// ColorimetricReference of IFD 0, a value that isn't defined is reported and ignored
fn read_colorimetric_reference(root: &IFD) -> ColorimetricReference {
  let Some(entry) = root.get_entry(DngTag::ColorimetricReference) else {
    return ColorimetricReference::default();
  };
  let value = entry.force_u16(0);
  ColorimetricReference::from_dng_value(value).unwrap_or_else(|| {
    log::warn!("DNG: unknown ColorimetricReference {}, the data is treated as scene-referred", value);
    ColorimetricReference::default()
  })
}

fn read_mask_image(ifd: &IFD, file: &RawSource, photometric: PhotometricInterpretation) -> Result<MaskImage> {
  let width = fetch_tiff_tag!(ifd, TiffCommonTag::ImageWidth).force_usize(0);
  let height = fetch_tiff_tag!(ifd, TiffCommonTag::ImageLength).force_usize(0);
  let cpp = ifd.get_entry(TiffCommonTag::SamplesPerPixel).map(|entry| entry.force_usize(0)).unwrap_or(1);
  let bps = ifd.get_entry(TiffCommonTag::BitsPerSample).map(|entry| entry.force_u32(0)).unwrap_or(1);
  let found = PhotometricInterpretation::extract(ifd)?;
  if found != Some(photometric) {
    return Err(decoder_error!("PhotometricInterpretation {:?} instead of {:?}", found, photometric));
  }
  if cpp != 1 {
    return Err(decoder_error!("{} samples per pixel", cpp));
  }
  let float = SampleFormat::extract(ifd)? == Some(SampleFormat::IEEEFP);
  if !float && !(8..=16).contains(&bps) {
    return Err(decoder_error!("{} bit integer samples are not supported", bps));
  }
  let data = plain_image_from_ifd_ext(ifd, file, false, false)?;
  let len = match &data {
    RawImageData::Integer(samples) => samples.len(),
    RawImageData::Float(samples) => samples.len(),
  };
  if len != width * height {
    return Err(decoder_error!("{} samples for {}x{} pixels", len, width, height));
  }
  Ok(MaskImage::new(width, height, bps, data))
}

#[cfg(test)]
mod tests {
  use std::io::Cursor;

  use super::DngDecoder;
  use crate::camera_profile::{
    CameraCalibration, CameraProfile, DefaultBlackRender, GainData, GainTableMap, IlluminantData, ProfileDynamicRange, ProfileEmbedPolicy, RgbTable, RgbTables,
    TableData,
  };
  use crate::cfa::CFA;
  use crate::decoders::{Camera, RawDecodeParams};
  use crate::dng::writer::DngWriter;
  use crate::dng::{
    CompressionParams, CropMode, DNG_VERSION_V1_0, DNG_VERSION_V1_1, DNG_VERSION_V1_4, DNG_VERSION_V1_7_1, DngCompression, DngPhotometricConversion,
    DngVersionNumber,
  };
  use crate::formats::tiff::PhotometricInterpretation;
  use crate::formats::tiff::Rational;
  use crate::formats::tiff::SampleFormat;
  use crate::formats::tiff::Value;
  use crate::formats::tiff::{DirectoryWriter, GenericTiffReader};
  use crate::imgop::{Dim2, Point, Rect};
  use crate::limits::{LimitError, Limits};
  use crate::mask::{MaskImage, SemanticMask};
  use crate::pixarray::PixU16;
  use crate::rawimage::{BlackLevel, CFAConfig, ColorimetricReference, RawImageData, RawPhotometricInterpretation, WhiteLevel};
  use crate::rawsource::RawSource;
  use crate::tags::{DngTag, TiffCommonTag};
  use crate::{RawImage, RawlerError};

  type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

  /// Synthetic 16x16 CFA image
  fn synthetic_rawimage() -> RawImage {
    let mut camera = Camera::new();
    camera.cfa = CFA::new("RGGB");
    camera.clean_make = "DNGLab".into();
    camera.clean_model = "Synthetic".into();
    let pixels: Vec<u16> = (0..16 * 16).map(|i| (i % 4096) as u16).collect();
    let photometric = RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(&camera));
    RawImage::new(
      camera,
      PixU16::new_with(pixels, 16, 16),
      1,
      [1.0, 1.0, 1.0, f32::NAN],
      photometric,
      Some(BlackLevel::new(&[0_u32, 0, 0, 0], 2, 2, 1)),
      Some(WhiteLevel::new_bits(12, 1)),
      false,
    )
  }

  /// Write `rawimage` uncompressed as DNG, `modify` can change the raw IFD before it is written
  fn write_dng(rawimage: &RawImage, modify: impl FnOnce(&mut DirectoryWriter)) -> TestResult<Vec<u8>> {
    write_dng_with(rawimage, DngCompression::Uncompressed, modify)
  }

  /// Write `rawimage` as DNG with `compression`, `modify` can change the raw IFD before it is written
  fn write_dng_with(rawimage: &RawImage, compression: DngCompression, modify: impl FnOnce(&mut DirectoryWriter)) -> TestResult<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      rawimage,
      CropMode::None,
      compression,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    modify(frame.ifd_mut());
    frame.finalize()?;
    dng.close()?;
    Ok(buf.into_inner())
  }

  fn decode_dng(data: &[u8]) -> TestResult<RawImage> {
    let source = RawSource::new_from_slice(data);
    let decoder = crate::get_decoder(&source)?;
    Ok(decoder.raw_image(&source, &RawDecodeParams::default(), false)?)
  }

  /// A dummy decode skips the pixels of strips (uncompressed) and tiles
  /// (lossless JPEG), the metadata is the same as for a full decode
  #[test]
  fn dummy_decode_skips_pixels() -> TestResult {
    for compression in [DngCompression::Uncompressed, DngCompression::Lossless] {
      let data = write_dng_with(&synthetic_rawimage(), compression, |_| {})?;
      let source = RawSource::new_from_slice(&data);
      let decoder = crate::get_decoder(&source)?;
      let full = decoder.raw_image(&source, &RawDecodeParams::default(), false)?;
      let dummy = decoder.raw_image(&source, &RawDecodeParams::default(), true)?;
      assert!(matches!(&full.data, RawImageData::Integer(pixels) if pixels.len() == 16 * 16));
      assert!(matches!(&dummy.data, RawImageData::Integer(pixels) if pixels.is_empty()), "{:?}", compression);
      assert_eq!((dummy.width, dummy.height, dummy.cpp), (full.width, full.height, full.cpp));
      assert_eq!(dummy.blacklevel, full.blacklevel);
      assert_eq!(dummy.whitelevel, full.whitelevel);
      assert_eq!(dummy.camera_profiles, full.camera_profiles);
    }
    Ok(())
  }

  /// Image size of `huge_dng()`, 2^58 pixels, no allocation can hold them
  const HUGE: u32 = 1 << 29;

  /// A DNG whose raw IFD declares `HUGE`x`HUGE` pixels, but holds the data of
  /// 16x16 pixels, stored with `compression` in strips (uncompressed) or a tile
  /// (lossless JPEG)
  fn huge_dng(compression: DngCompression) -> TestResult<Vec<u8>> {
    write_dng_with(&synthetic_rawimage(), compression, |ifd| {
      ifd.add_tag(TiffCommonTag::ImageWidth, HUGE);
      ifd.add_tag(TiffCommonTag::ImageLength, HUGE);
      if compression == DngCompression::Lossless {
        // The lossless JPEG data as an uncompressed tile of the image size
        ifd.add_tag(TiffCommonTag::Compression, 1_u16);
        ifd.add_tag(TiffCommonTag::TileWidth, HUGE);
        ifd.add_tag(TiffCommonTag::TileLength, HUGE);
      }
    })
  }

  /// A dummy decode reads the size of an image without allocating its pixels
  #[test]
  fn dummy_decode_allocates_no_pixels() -> TestResult {
    for compression in [DngCompression::Uncompressed, DngCompression::Lossless] {
      let data = huge_dng(compression)?;
      let source = RawSource::new_from_slice(&data);
      let decoder = crate::get_decoder(&source)?;
      let dummy = decoder.raw_image(&source, &RawDecodeParams::default(), true)?;
      assert_eq!((dummy.width, dummy.height), (HUGE as usize, HUGE as usize), "{:?}", compression);
    }
    Ok(())
  }

  /// Uncompressed strips and tiles must hold the data of the image, which is
  /// checked before the image is allocated
  #[test]
  fn missing_uncompressed_data_is_an_error() -> TestResult {
    for (compression, expected) in [(DngCompression::Uncompressed, "the strips have"), (DngCompression::Lossless, "tile 0 of")] {
      let err = decode_dng(&huge_dng(compression)?).err().map(|err| err.to_string());
      assert!(err.as_ref().is_some_and(|err| err.contains(expected)), "{:?}", err);
    }
    Ok(())
  }

  /// Compressed data has no fixed size, an image that can't be allocated is
  /// an error, not an abort
  #[test]
  fn image_that_cant_be_allocated_is_an_error() -> TestResult {
    let data = write_dng_with(&synthetic_rawimage(), DngCompression::Lossless, |ifd| {
      for tag in [
        TiffCommonTag::ImageWidth,
        TiffCommonTag::ImageLength,
        TiffCommonTag::TileWidth,
        TiffCommonTag::TileLength,
      ] {
        ifd.add_tag(tag, HUGE);
      }
    })?;
    let err = decode_dng(&data).err().and_then(|err| err.downcast::<RawlerError>().ok());
    assert!(matches!(err.as_deref(), Some(RawlerError::Limit(LimitError::OutOfMemory { .. }))), "{:?}", err);
    Ok(())
  }

  /// Decodes `data` with `limits`, the limit error if there is one
  fn decode_with_limits(data: &[u8], limits: Limits, dummy: bool) -> TestResult<std::result::Result<RawImage, LimitError>> {
    let source = RawSource::new_from_slice(data);
    let decoder = crate::get_decoder(&source)?;
    let params = RawDecodeParams { limits, ..Default::default() };
    match decoder.raw_image(&source, &params, dummy) {
      Ok(image) => Ok(Ok(image)),
      Err(RawlerError::Limit(err)) => Ok(Err(err)),
      Err(err) => Err(err.into()),
    }
  }

  #[test]
  fn pixel_limit_is_checked_before_decoding() -> TestResult {
    let data = write_dng(&synthetic_rawimage(), |_| {})?;
    for dummy in [false, true] {
      assert!(decode_with_limits(&data, Limits::default().with_max_pixels(16 * 16), dummy)?.is_ok());
      let err = decode_with_limits(&data, Limits::default().with_max_pixels(16 * 16 - 1), dummy)?.err();
      assert_eq!(
        err,
        Some(LimitError::Pixels {
          width: 16,
          height: 16,
          limit: 255
        })
      );
    }
    // The size of an image whose data is missing
    let err = decode_with_limits(&huge_dng(DngCompression::Uncompressed)?, Limits::default().with_max_pixels(1 << 28), false)?.err();
    assert!(matches!(err, Some(LimitError::Pixels { .. })), "{:?}", err);
    Ok(())
  }

  #[test]
  fn alloc_limit_applies_to_image_buffers() -> TestResult {
    // 16x16 samples of 2 bytes in strips (uncompressed), and in a tile of
    // 256x256 samples (lossless JPEG)
    for (compression, bytes) in [(DngCompression::Uncompressed, 512), (DngCompression::Lossless, 256 * 256 * 2)] {
      let data = write_dng_with(&synthetic_rawimage(), compression, |_| {})?;
      assert!(decode_with_limits(&data, Limits::default().with_max_alloc_bytes(bytes), false)?.is_ok());
      let err = decode_with_limits(&data, Limits::default().with_max_alloc_bytes(bytes - 1), false)?.err();
      assert_eq!(err, Some(LimitError::AllocBytes { bytes, limit: bytes - 1 }), "{:?}", compression);
      // A dummy decode allocates no pixels
      assert!(decode_with_limits(&data, Limits::default().with_max_alloc_bytes(0), true)?.is_ok());
    }
    Ok(())
  }

  #[test]
  fn invalid_samples_and_bits_are_an_error() -> TestResult {
    let data = write_dng(&synthetic_rawimage(), |ifd| ifd.add_tag(TiffCommonTag::SamplesPerPixel, 0_u16))?;
    let err = decode_dng(&data).err().map(|err| err.to_string());
    assert!(err.as_ref().is_some_and(|err| err.contains("without samples per pixel")), "{:?}", err);
    // Without WhiteLevel, the white level is computed from the bits per sample
    let data = write_dng(&synthetic_rawimage(), |ifd| {
      ifd.add_tag(TiffCommonTag::BitsPerSample, 40_u16);
      ifd.remove_tag(TiffCommonTag::WhiteLevel);
    })?;
    let err = decode_dng(&data).err().map(|err| err.to_string());
    assert!(err.as_ref().is_some_and(|err| err.contains("40 bits per sample")), "{:?}", err);
    Ok(())
  }

  #[test]
  fn as_shot_neutral_of_zero_is_unknown() -> TestResult {
    let wb = decode_wb(&[Rational::new(1, 2), Rational::new(0, 1), Rational::new(1, 4)])?;
    assert!(wb.iter().all(|v| v.is_nan()));
    Ok(())
  }

  #[test]
  fn invalid_tiles_and_strips_are_an_error() -> TestResult {
    // Lossless JPEG is stored in tiles
    for (tag, value) in [(TiffCommonTag::TileWidth, 0_u32), (TiffCommonTag::TileLength, 0)] {
      let data = write_dng_with(&synthetic_rawimage(), DngCompression::Lossless, |ifd| ifd.add_tag(tag, value))?;
      let err = decode_dng(&data).err().map(|err| err.to_string());
      assert!(err.as_ref().is_some_and(|err| err.contains("Tiles of")), "{:?}: {:?}", tag, err);
    }
    // Uncompressed data is stored in strips
    let data = write_dng(&synthetic_rawimage(), |ifd| ifd.add_tag(TiffCommonTag::RowsPerStrip, 0_u32))?;
    let err = decode_dng(&data).err().map(|err| err.to_string());
    assert!(err.as_ref().is_some_and(|err| err.contains("0 rows")), "{:?}", err);
    // Two strips that aren't contiguous are decoded one by one, 4 rows per
    // strip need 4 of them, even if the two hold the bytes of the image
    let data = write_dng(&synthetic_rawimage(), |ifd| {
      ifd.add_tag(TiffCommonTag::StripOffsets, &[8_u32, 300][..]);
      ifd.add_tag(TiffCommonTag::StripByteCounts, &[256_u32, 256][..]);
      ifd.add_tag(TiffCommonTag::RowsPerStrip, 4_u32);
    })?;
    let err = decode_dng(&data).err().map(|err| err.to_string());
    assert!(err.as_ref().is_some_and(|err| err.contains("Strip 2 is missing")), "{:?}", err);
    Ok(())
  }

  #[test]
  fn areas_that_dont_fit_are_ignored() -> TestResult {
    // Top, left, bottom, right of an inverted ActiveArea and one past the image
    for area in [[8_u32, 0, 4, 16], [0, 0, 20, 16]] {
      let image = decode_dng(&write_dng(&synthetic_rawimage(), |ifd| ifd.add_tag(DngTag::ActiveArea, &area[..]))?)?;
      assert_eq!(image.active_area, None, "{:?}", area);
    }
    // A DefaultCrop past the image, relative to the ActiveArea
    let image = decode_dng(&write_dng(&synthetic_rawimage(), |ifd| {
      ifd.add_tag(DngTag::ActiveArea, &[2_u32, 2, 16, 16][..]);
      ifd.add_tag(DngTag::DefaultCropOrigin, &[0_u32, 0][..]);
      ifd.add_tag(DngTag::DefaultCropSize, &[16_u32, 16][..]);
    })?)?;
    assert_eq!(image.active_area, Some(Rect::new(Point::new(2, 2), Dim2::new(14, 14))));
    assert_eq!(image.crop_area, None);
    Ok(())
  }

  #[test]
  fn baseline_exposure_is_written_from_rawimage() -> TestResult {
    use crate::formats::tiff::SRational;

    let mut rawimage = synthetic_rawimage();
    assert_eq!(decode_dng(&write_dng(&rawimage, |_| {})?)?.baseline_exposure, None);

    for exposure in [SRational::new(1, 1), SRational::new(-1, 2)] {
      rawimage.baseline_exposure = Some(exposure);
      assert_eq!(decode_dng(&write_dng(&rawimage, |_| {})?)?.baseline_exposure, Some(exposure));
    }
    Ok(())
  }

  /// DNG with `exposure` stored as BaselineExposure
  fn write_dng_with_baseline_exposure(exposure: impl Into<Value>) -> TestResult<Vec<u8>> {
    let rawimage = synthetic_rawimage();
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(&rawimage)?;
    dng.root_ifd_mut().add_tag(DngTag::BaselineExposure, exposure);
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.close()?;
    Ok(buf.into_inner())
  }

  #[test]
  fn baseline_exposure_of_another_type_is_read() -> TestResult {
    use crate::formats::tiff::SRational;

    let data = write_dng_with_baseline_exposure(0.5_f32)?;
    assert_eq!(decode_dng(&data)?.baseline_exposure, Some(SRational::new(1, 2)));
    Ok(())
  }

  #[test]
  fn convert_keeps_the_stored_baseline_exposure() -> TestResult {
    use crate::decoders::{Decoder, WellKnownIFD};
    use crate::dng::convert::{ConvertParams, convert_raw_source};
    use crate::formats::tiff::SRational;

    // 1/3 would change if the value was rounded on its way through RawImage
    let exposure = SRational::new(1, 3);
    let source = write_dng_with_baseline_exposure(exposure)?;

    let params = ConvertParams::default().with_preview(false).with_thumbnail(false);
    let mut output = Cursor::new(Vec::new());
    convert_raw_source(&RawSource::new_from_slice(&source), &mut output, "synthetic.dng", &params)?;
    let output = output.into_inner();
    let root = dng_decoder(&output)?
      .ifd(&RawSource::new_from_slice(&output), &RawDecodeParams::default(), WellKnownIFD::Root)?
      .ok_or("root IFD not found")?;
    let stored = root.get_entry(DngTag::BaselineExposure).map(|entry| entry.value.clone());
    assert_eq!(stored, Some(Value::SRational(vec![exposure])));
    Ok(())
  }

  /// Output whose writes fail
  struct FailingOutput;

  impl std::io::Write for FailingOutput {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
      Err(std::io::Error::other("disk full"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
      Ok(())
    }
  }

  impl std::io::Seek for FailingOutput {
    fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
      Ok(0)
    }
  }

  #[test]
  fn failing_dng_write_is_a_general_error() -> TestResult {
    use crate::dng::convert::{ConvertParams, convert_raw_source};
    use crate::dng::writer::DngError;
    use std::error::Error;

    let source = write_dng_with_baseline_exposure(0.5_f32)?;
    let params = ConvertParams::default().with_preview(false).with_thumbnail(false);
    let err = convert_raw_source(&RawSource::new_from_slice(&source), &mut FailingOutput, "synthetic.dng", &params)
      .err()
      .ok_or("the conversion succeeded")?;
    assert!(
      matches!(&err, crate::RawlerError::General { message, .. } if message == "Failed to write the DNG file"),
      "{:?}",
      err
    );
    let context = err.source().ok_or("the error has no context")?;
    assert!(context.downcast_ref::<DngError>().is_some(), "{:?}", context);
    Ok(())
  }

  #[test]
  fn float_whitelevel_defaults_to_one() -> TestResult {
    let mut rawimage = synthetic_rawimage();
    rawimage.data = RawImageData::Float((0..16 * 16).map(|i| i as f32 / 256.0).collect());
    rawimage.whitelevel = WhiteLevel::new(vec![1]);
    let data = write_dng(&rawimage, |ifd| ifd.remove_tag(TiffCommonTag::WhiteLevel))?;
    assert_eq!(decode_dng(&data)?.whitelevel.0, vec![1]);
    Ok(())
  }

  #[test]
  fn masked_areas_roundtrip() -> TestResult {
    let mut rawimage = synthetic_rawimage();
    rawimage.blacklevel = BlackLevel::new(&[64_u32; 4], 2, 2, 1);
    rawimage.active_area = Some(Rect::new(Point::new(3, 2), Dim2::new(12, 14)));
    // Rows above and columns left of the ActiveArea, top and left differ
    rawimage.blackareas = vec![Rect::new(Point::new(3, 0), Dim2::new(12, 2)), Rect::new(Point::new(0, 2), Dim2::new(2, 14))];
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(&rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::ActiveArea,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.close()?;

    let decoded = decode_dng(&buf.into_inner())?;
    assert_eq!(decoded.active_area, rawimage.active_area);
    assert_eq!(decoded.blackareas, rawimage.blackareas);
    // The black level is not measured in the masked areas
    assert_eq!(decoded.blacklevel, rawimage.blacklevel);
    Ok(())
  }

  /// Masked areas of a DNG file with the ActiveArea (2, 2, 16, 16) and the MaskedAreas `areas`
  fn decode_masked_areas(areas: Value) -> TestResult<Vec<Rect>> {
    let data = write_dng(&synthetic_rawimage(), |ifd| {
      ifd.add_tag(DngTag::ActiveArea, [2_u16, 2, 16, 16]);
      ifd.add_tag(DngTag::MaskedAreas, areas);
    })?;
    Ok(decode_dng(&data)?.blackareas)
  }

  #[test]
  fn masked_areas_short_and_long() -> TestResult {
    let expected = [Rect::new(Point::new(2, 0), Dim2::new(14, 2)), Rect::new(Point::new(0, 2), Dim2::new(2, 14))];
    assert_eq!(decode_masked_areas(Value::Short(vec![0, 2, 2, 16, 2, 0, 16, 2]))?, expected);
    assert_eq!(decode_masked_areas(Value::Long(vec![0, 2, 2, 16, 2, 0, 16, 2]))?, expected);
    // The first four rectangles are used
    let pixels = Value::Short(vec![0, 0, 1, 1, 0, 1, 1, 2, 1, 0, 2, 1, 1, 1, 2, 2, 0, 5, 1, 6]);
    let pixel = |x: usize, y: usize| Rect::new(Point::new(x, y), Dim2::new(1, 1));
    assert_eq!(decode_masked_areas(pixels)?, [pixel(0, 0), pixel(1, 0), pixel(0, 1), pixel(1, 1)]);
    Ok(())
  }

  #[test]
  fn invalid_masked_areas_are_ignored() -> TestResult {
    for areas in [
      // Not a multiple of 4 values or not SHORT or LONG
      Value::Short(vec![0, 0, 2, 16, 0, 0]),
      Value::Rational(vec![Rational::new(0, 1), Rational::new(0, 1), Rational::new(2, 1), Rational::new(16, 1)]),
      // Bottom above top
      Value::Short(vec![2, 0, 0, 2]),
      // Exceeds the image, overlaps the ActiveArea or another area
      Value::Short(vec![0, 0, 2, 17]),
      Value::Short(vec![0, 0, 3, 16]),
      Value::Short(vec![0, 0, 2, 16, 1, 0, 16, 2]),
    ] {
      assert_eq!(decode_masked_areas(areas.clone())?, [], "{:?}", areas);
    }
    Ok(())
  }

  #[test]
  fn raw_ifd_requires_subfile_type_zero() -> TestResult {
    let rawimage = synthetic_rawimage();
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(&rawimage)?;
    // Transparency mask (NewSubFileType 4) with a different size, written before the raw image
    let mut mask = dng.subframe(4);
    mask.rgb_image_u8(&[0; 8 * 8 * 3], 8, 8, DngCompression::Uncompressed, &CompressionParams::default())?;
    mask.finalize()?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.close()?;

    let decoded = decode_dng(&buf.into_inner())?;
    assert_eq!((decoded.width, decoded.height), (16, 16));
    Ok(())
  }

  /// Write a DNG with the given AsShotNeutral values and return the decoded WB coefficients
  fn decode_wb(as_shot_neutral: &[Rational]) -> TestResult<[f32; 4]> {
    let rawimage = synthetic_rawimage();
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(&rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.root_ifd_mut().add_tag(DngTag::AsShotNeutral, as_shot_neutral);
    dng.close()?;
    Ok(decode_dng(&buf.into_inner())?.wb_coeffs)
  }

  /// Write a DNG with AsShotNeutral 0.5, 1.0, 0.25 and the given ColorimetricReference value
  fn decode_with_colorimetric_reference(value: u16) -> TestResult<RawImage> {
    let rawimage = synthetic_rawimage();
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(&rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    let neutral = [Rational::new(1, 2), Rational::new(1, 1), Rational::new(1, 4)];
    dng.root_ifd_mut().add_tag(DngTag::AsShotNeutral, neutral.as_slice());
    dng.root_ifd_mut().add_tag(DngTag::ColorimetricReference, value);
    dng.close()?;
    decode_dng(&buf.into_inner())
  }

  #[test]
  fn output_referred_data_is_white_balanced() -> TestResult {
    let decoded = decode_with_colorimetric_reference(0)?;
    assert_eq!(decoded.colorimetric_reference, ColorimetricReference::SceneReferred);
    assert_eq!(decoded.wb_coeffs[..3], [2.0, 1.0, 4.0]);
    // Like in the DNG SDK, AsShotNeutral is ignored for output-referred data
    for (value, reference) in [(1, ColorimetricReference::OutputReferred), (2, ColorimetricReference::OutputReferredHdr)] {
      let decoded = decode_with_colorimetric_reference(value)?;
      assert_eq!(decoded.colorimetric_reference, reference);
      assert_eq!(decoded.wb_coeffs, [1.0; 4]);
    }
    // A value that isn't defined is treated as scene-referred
    let decoded = decode_with_colorimetric_reference(3)?;
    assert_eq!(decoded.colorimetric_reference, ColorimetricReference::SceneReferred);
    assert_eq!(decoded.wb_coeffs[..3], [2.0, 1.0, 4.0]);
    Ok(())
  }

  #[test]
  fn colorimetric_reference_survives_dng_conversion() -> TestResult {
    use crate::dng::convert::{ConvertParams, convert_raw_source};

    let mut rawimage = synthetic_rawimage_with_profiles();
    rawimage.colorimetric_reference = ColorimetricReference::OutputReferred;
    let source = RawSource::new_from_slice(&write_dng(&rawimage, |_| {})?);
    let params = ConvertParams::default().with_embedded(false).with_preview(false).with_thumbnail(false);
    let mut output = Cursor::new(Vec::new());
    convert_raw_source(&source, &mut output, "output_referred.dng", &params)?;

    let decoded = decode_dng(output.get_ref())?;
    assert_eq!(decoded.colorimetric_reference, ColorimetricReference::OutputReferred);
    assert_eq!(decoded.wb_coeffs, [1.0; 4]);
    Ok(())
  }

  #[test]
  fn as_shot_neutral_with_four_planes() -> TestResult {
    let wb = decode_wb(&[Rational::new(1, 2), Rational::new(1, 1), Rational::new(1, 4), Rational::new(1, 5)])?;
    assert_eq!(wb, [2.0, 1.0, 4.0, 5.0]);
    Ok(())
  }

  #[test]
  fn as_shot_neutral_with_three_planes() -> TestResult {
    let wb = decode_wb(&[Rational::new(1, 2), Rational::new(1, 1), Rational::new(1, 4)])?;
    assert_eq!(wb[..3], [2.0, 1.0, 4.0]);
    assert!(wb[3].is_nan());
    Ok(())
  }

  /// AsShotWhiteXY is mapped to the camera neutral by AB * CC * CM
  #[test]
  fn as_shot_white_xy_with_calibration() -> TestResult {
    use crate::imgop::{
      matrix::{diagonal, multiply, transform_2d},
      xyz::{Illuminant, xy_whitepoint_to_wb_coeff},
    };

    let color_matrix = [[0.6722, -0.0635, -0.0963], [-0.4287, 1.246, 0.2028], [-0.0908, 0.2162, 0.5668]];
    let calibration = [[1.0, 0.1, 0.0], [0.0, 0.9, 0.05], [0.0, 0.0, 1.1]];
    let balance = [1.0, 0.5, 2.0];
    let mut rawimage = synthetic_rawimage();
    let mut profile = CameraProfile::default();
    profile.calibration_illuminant[0] = Some(Illuminant::D65);
    profile.color_matrix[0] = Some(transform_2d(&color_matrix));
    rawimage.camera_profiles = vec![profile];
    rawimage.camera_calibration = CameraCalibration {
      matrices: [Some(transform_2d(&calibration)), None, None],
      signature: None,
    };
    rawimage.analog_balance = Some(balance.to_vec());

    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(&rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.root_ifd_mut().remove_tag(DngTag::AsShotNeutral);
    dng
      .root_ifd_mut()
      .add_tag(DngTag::AsShotWhiteXY, [Rational::new(3127, 10000), Rational::new(3290, 10000)]);
    dng.close()?;

    let wb = decode_dng(&buf.into_inner())?.wb_coeffs;
    let xyz2cam = multiply(&diagonal(&balance), &multiply(&calibration, &color_matrix));
    let expected = xy_whitepoint_to_wb_coeff(0.3127, 0.329, &xyz2cam);
    for (coeff, expected) in wb.iter().zip(expected) {
      assert!((coeff - expected).abs() < 1e-4, "{:?} != {:?}", wb, expected);
    }
    assert!(wb[3].is_nan());
    // Without AB * CC the white balance would differ
    let uncalibrated = xy_whitepoint_to_wb_coeff(0.3127, 0.329, &color_matrix);
    assert!(wb.iter().zip(uncalibrated).any(|(coeff, other)| (coeff - other).abs() > 0.01));
    Ok(())
  }

  /// Find the inline DNGBackwardVersion IFD entry in `data` (written in native byte order)
  fn find_backward_version_entry(data: &[u8]) -> usize {
    let pattern: Vec<u8> = [&50707_u16.to_ne_bytes()[..], &1_u16.to_ne_bytes(), &4_u32.to_ne_bytes()].concat();
    data
      .windows(pattern.len())
      .position(|w| w == pattern)
      .expect("DNGBackwardVersion entry not found")
  }

  fn dng_decoder(data: &[u8]) -> TestResult<DngDecoder<'static>> {
    let source = RawSource::new_from_slice(data);
    let tiff = GenericTiffReader::new_with_buffer(data, 0, 0, None)?;
    Ok(DngDecoder::new(&source, tiff, crate::global_loader())?)
  }

  #[test]
  fn dng_backward_version_from_tag() -> TestResult {
    let mut data = write_dng(&synthetic_rawimage(), |_| {})?;
    let entry = find_backward_version_entry(&data);
    // Newer than supported, decoder warns but continues
    data[entry + 8..entry + 12].copy_from_slice(&[1, 8, 0, 0]);
    let decoder = dng_decoder(&data)?;
    assert_eq!(decoder.dng_backward_version(), Some(DngVersionNumber([1, 8, 0, 0])));
    assert_eq!(decoder.dng_version(), Some(DNG_VERSION_V1_7_1));
    Ok(())
  }

  #[test]
  fn dng_backward_version_defaults_to_dng_version() -> TestResult {
    let rawimage = synthetic_rawimage();
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new_with_version(&mut buf, DngVersionNumber([1, 4, 2, 1]), DNG_VERSION_V1_4)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.close()?;
    let mut data = buf.into_inner();
    // Rename the DNGBackwardVersion entry to an unused tag
    let entry = find_backward_version_entry(&data);
    data[entry..entry + 2].copy_from_slice(&0xFFFE_u16.to_ne_bytes());
    let decoder = dng_decoder(&data)?;
    assert_eq!(decoder.dng_backward_version(), Some(DngVersionNumber([1, 4, 0, 0])));
    Ok(())
  }

  /// Write a lossless DNG with the given DNGVersion. The image has a jump of 32768
  /// between same-colored pixels, which needs the special-cased 16-bit LJPEG difference.
  fn lossless_dng_with_32768_diff(dng_version: DngVersionNumber) -> TestResult<(Vec<u8>, Vec<u16>)> {
    let mut rawimage = synthetic_rawimage();
    let pixels: Vec<u16> = (0..16 * 16).map(|i| if i % 16 < 8 { 0 } else { 32768 }).collect();
    rawimage.data = RawImageData::Integer(pixels.clone());
    rawimage.whitelevel = WhiteLevel::new_bits(16, 1);
    rawimage.bps = 16;
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new_with_version(&mut buf, dng_version, DNG_VERSION_V1_0)?;
    dng.load_base_tags(&rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::None,
      DngCompression::Lossless,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.close()?;
    Ok((buf.into_inner(), pixels))
  }

  fn integer_data(image: RawImage) -> Option<Vec<u16>> {
    match image.data {
      RawImageData::Integer(data) => Some(data),
      RawImageData::Float(_) => None,
    }
  }

  #[test]
  fn ljpeg_dng_bug_depends_on_dng_version() -> TestResult {
    // DNG 1.1: compliant LJPEG decoding, the image matches
    let (data, pixels) = lossless_dng_with_32768_diff(DNG_VERSION_V1_1)?;
    assert_eq!(integer_data(decode_dng(&data)?), Some(pixels));

    // DNG 1.0: the decoder expects the old 16-bit deviation. The compliant
    // stream from our encoder is therefore not decoded to the same image.
    let (data, pixels) = lossless_dng_with_32768_diff(DNG_VERSION_V1_0)?;
    // The decoder may also fail to decode the stream.
    if let Ok(image) = decode_dng(&data) {
      assert_ne!(integer_data(image), Some(pixels));
    }
    Ok(())
  }

  /// Zlib compress `data`
  fn zlib(data: &[u8]) -> TestResult<Vec<u8>> {
    use libflate::zlib::Encoder;
    use std::io::Write;

    let mut encoder = Encoder::new(Vec::new())?;
    encoder.write_all(data)?;
    Ok(encoder.finish().into_result()?)
  }

  /// Write a 16x16 DNG whose raw image is a single Deflate compressed strip
  fn write_deflate_dng(compressed: &[u8], bits: u16, sample_format: SampleFormat, predictor: Option<u16>) -> TestResult<Vec<u8>> {
    use crate::formats::tiff::CompressionMethod;

    let rawimage = synthetic_rawimage();
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(&rawimage)?;
    let offset = dng.dng.write_data(compressed)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    // Replace the 16 bit image data by the deflate compressed data
    let ifd = frame.ifd_mut();
    ifd.add_tag(TiffCommonTag::BitsPerSample, bits);
    ifd.add_tag(TiffCommonTag::SampleFormat, sample_format);
    ifd.add_tag(TiffCommonTag::Compression, CompressionMethod::Deflate);
    match predictor {
      Some(predictor) => ifd.add_tag(TiffCommonTag::Predictor, predictor),
      None => ifd.remove_tag(TiffCommonTag::Predictor),
    }
    ifd.add_tag(TiffCommonTag::StripOffsets, offset);
    ifd.add_tag(TiffCommonTag::StripByteCounts, compressed.len() as u32);
    ifd.add_tag(TiffCommonTag::RowsPerStrip, 16_u32);
    ifd.remove_tag(TiffCommonTag::WhiteLevel);
    frame.finalize()?;
    dng.close()?;
    Ok(buf.into_inner())
  }

  fn float_data(image: RawImage) -> Vec<f32> {
    match image.data {
      RawImageData::Float(data) => data,
      RawImageData::Integer(_) => panic!("expected float data"),
    }
  }

  #[test]
  fn integer_32bit_deflate() -> TestResult {
    // Values above u16 range, but exact in f32 (< 2^24)
    let samples: Vec<u32> = (0..16 * 16_u32).map(|i| i * 50_000 % (1 << 24)).collect();
    // Horizontal difference (predictor 2) per row, native byte order
    let mut predicted = Vec::new();
    for row in samples.as_chunks::<16>().0 {
      for col in 0..16 {
        let v = if col > 0 { row[col].wrapping_sub(row[col - 1]) } else { row[col] };
        predicted.extend_from_slice(&v.to_ne_bytes());
      }
    }
    let data = write_deflate_dng(&zlib(&predicted)?, 32, SampleFormat::Uint, Some(2))?;

    let decoded = decode_dng(&data)?;
    assert_eq!(decoded.whitelevel.0, vec![u32::MAX]);
    assert_eq!(float_data(decoded), samples.iter().map(|v| *v as f32).collect::<Vec<_>>());
    Ok(())
  }

  /// Float samples for 16x16 image
  fn float_samples() -> Vec<f32> {
    (0..16 * 16).map(|i| i as f32 / 256.0).collect()
  }

  #[test]
  fn float_deflate_strips_without_predictor() -> TestResult {
    // No Predictor tag, samples in native byte order
    let samples = float_samples();
    let raw: Vec<u8> = samples.iter().flat_map(|v| v.to_ne_bytes()).collect();
    let data = write_deflate_dng(&zlib(&raw)?, 32, SampleFormat::IEEEFP, None)?;

    let decoded = decode_dng(&data)?;
    assert_eq!(decoded.whitelevel.0, vec![1]);
    assert_eq!(float_data(decoded), samples);
    Ok(())
  }

  #[test]
  fn float_deflate_strips_fp_predictor() -> TestResult {
    // Floating point predictor 3: byte planes per row (big endian), then byte delta
    let samples = float_samples();
    let mut predicted = Vec::new();
    for row in samples.as_chunks::<16>().0 {
      let mut bytes = vec![0_u8; 16 * 4];
      for (col, v) in row.iter().enumerate() {
        for (b, byte) in v.to_be_bytes().into_iter().enumerate() {
          bytes[b * 16 + col] = byte;
        }
      }
      for i in (1..bytes.len()).rev() {
        bytes[i] = bytes[i].wrapping_sub(bytes[i - 1]);
      }
      predicted.extend_from_slice(&bytes);
    }
    let data = write_deflate_dng(&zlib(&predicted)?, 32, SampleFormat::IEEEFP, Some(3))?;
    assert_eq!(float_data(decode_dng(&data)?), samples);
    Ok(())
  }

  /// Rows in interleaved field order: rows 0, n, 2n, ..., then 1, n+1, ...
  fn to_field_order(image: &[u16], width: usize, factor: usize) -> Vec<u16> {
    let height = image.len() / width;
    (0..factor)
      .flat_map(|field| (field..height).step_by(factor))
      .flat_map(|row| image[row * width..(row + 1) * width].to_vec())
      .collect()
  }

  /// Whole image as a single tile in sub-tile block order
  fn to_block_order(image: &[u16], width: usize, block_rows: usize, block_cols: usize) -> Vec<u16> {
    let height = image.len() / width;
    let mut out = Vec::with_capacity(image.len());
    for block_y in (0..height).step_by(block_rows) {
      for block_x in (0..width).step_by(block_cols) {
        for row in block_y..block_y + block_rows {
          out.extend_from_slice(&image[row * width + block_x..row * width + block_x + block_cols]);
        }
      }
    }
    out
  }

  /// Write the synthetic image with `stored` as image data and decode it again
  fn decode_stored_layout(stored: Vec<u16>, modify: impl FnOnce(&mut DirectoryWriter)) -> TestResult<Option<Vec<u16>>> {
    let mut rawimage = synthetic_rawimage();
    rawimage.data = RawImageData::Integer(stored);
    Ok(integer_data(decode_dng(&write_dng(&rawimage, modify)?)?))
  }

  fn synthetic_pixels() -> Vec<u16> {
    match synthetic_rawimage().data {
      RawImageData::Integer(data) => data,
      RawImageData::Float(_) => unreachable!(),
    }
  }

  #[test]
  fn row_interleave_factor() -> TestResult {
    let image = synthetic_pixels();
    let decoded = decode_stored_layout(to_field_order(&image, 16, 3), |ifd| ifd.add_tag(DngTag::RowInterleaveFactor, 3_u16))?;
    assert_eq!(decoded, Some(image));
    Ok(())
  }

  #[test]
  fn sub_tile_block_size() -> TestResult {
    let image = synthetic_pixels();
    let decoded = decode_stored_layout(to_block_order(&image, 16, 2, 4), |ifd| ifd.add_tag(DngTag::SubTileBlockSize, [2_u16, 4]))?;
    assert_eq!(decoded, Some(image));
    Ok(())
  }

  #[test]
  fn sub_tile_block_size_with_row_interleave() -> TestResult {
    // Rows are interleaved first, the result is stored in sub-tile blocks
    let image = synthetic_pixels();
    let stored = to_block_order(&to_field_order(&image, 16, 2), 16, 4, 2);
    let decoded = decode_stored_layout(stored, |ifd| {
      ifd.add_tag(DngTag::RowInterleaveFactor, 2_u16);
      ifd.add_tag(DngTag::SubTileBlockSize, [4_u16, 2]);
    })?;
    assert_eq!(decoded, Some(image));
    Ok(())
  }

  #[test]
  fn row_interleave_factor_float() -> TestResult {
    let image = float_samples();
    let stored: Vec<f32> = (0..2)
      .flat_map(|field| (field..16).step_by(2))
      .flat_map(|row| image[row * 16..(row + 1) * 16].to_vec())
      .collect();
    let mut rawimage = synthetic_rawimage();
    rawimage.data = RawImageData::Float(stored);
    rawimage.whitelevel = WhiteLevel::new(vec![1]);
    let data = write_dng(&rawimage, |ifd| ifd.add_tag(DngTag::RowInterleaveFactor, 2_u16))?;
    assert_eq!(float_data(decode_dng(&data)?), image);
    Ok(())
  }

  #[test]
  fn unsupported_photometric_is_error() -> TestResult {
    use crate::formats::tiff::PhotometricInterpretation;

    let data = write_dng(&synthetic_rawimage(), |ifd| {
      ifd.add_tag(TiffCommonTag::PhotometricInt, PhotometricInterpretation::RGB)
    })?;
    assert!(decode_dng(&data).is_err());
    Ok(())
  }

  #[test]
  fn unsupported_sample_format_is_error() -> TestResult {
    let data = write_dng(&synthetic_rawimage(), |ifd| ifd.add_tag(TiffCommonTag::SampleFormat, SampleFormat::Int))?;
    assert!(decode_dng(&data).is_err());
    Ok(())
  }

  #[test]
  fn monochrome_black_is_zero_roundtrip() -> TestResult {
    let mut rawimage = synthetic_rawimage();
    rawimage.photometric = RawPhotometricInterpretation::BlackIsZero;
    let data = write_dng(&rawimage, |_| {})?;
    let decoded = decode_dng(&data)?;
    assert!(matches!(decoded.photometric, RawPhotometricInterpretation::BlackIsZero));
    assert_eq!(integer_data(decoded), Some(synthetic_pixels()));
    Ok(())
  }

  /// Synthetic 16x16 CYGM image with color matrices for A and D65
  fn synthetic_cygm_rawimage() -> RawImage {
    use crate::cfa::PlaneColor;
    use crate::imgop::{
      matrix::{multiply, transform_2d},
      xyz::{Illuminant, XYZ_TO_SRGB_D65},
    };

    let mut camera = Camera::new();
    camera.cfa = CFA::new("CYGM");
    camera.plane_color = PlaneColor::new("CYGM");
    camera.clean_make = "DNGLab".into();
    camera.clean_model = "Synthetic".into();
    // cyan = G + B, yellow = R + G, green = G, magenta = R + B
    let rgb2cam = [[0.0, 1.0, 1.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0], [1.0, 0.0, 1.0]];
    let xyz2cam = transform_2d(&multiply(&rgb2cam, &XYZ_TO_SRGB_D65));
    camera.color_matrix.insert(Illuminant::A, xyz2cam.iter().map(|v| v * 1.1).collect());
    camera.color_matrix.insert(Illuminant::D65, xyz2cam);
    let photometric = RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(&camera));
    RawImage::new(
      camera,
      PixU16::new_with(synthetic_pixels(), 16, 16),
      1,
      [1.0, 1.0, 1.0, 1.0],
      photometric,
      Some(BlackLevel::new(&[0_u32, 0, 0, 0], 2, 2, 1)),
      Some(WhiteLevel::new_bits(12, 1)),
      false,
    )
  }

  #[test]
  fn cfa_plane_color_roundtrip() -> TestResult {
    use crate::cfa::PlaneColor;

    let rawimage = synthetic_cygm_rawimage();
    let decoded = decode_dng(&write_dng(&rawimage, |_| {})?)?;
    assert_eq!(decoded.camera.plane_color.colors, PlaneColor::new("CYGM").colors);
    // Without CFAPlaneColor, the planes are red, green, blue
    let decoded = decode_dng(&write_dng(&rawimage, |ifd| ifd.remove_tag(DngTag::CFAPlaneColor))?)?;
    assert_eq!(decoded.camera.plane_color.colors, PlaneColor::default().colors);
    Ok(())
  }

  #[test]
  fn reduction_matrix_roundtrip() -> TestResult {
    use crate::formats::tiff::reader::TiffReader;
    use crate::imgop::xyz::Illuminant;

    let mut rawimage = synthetic_cygm_rawimage();
    // Matrix of the camera definition for A, the matrix for D65 is calculated
    let provided = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.5, 0.0, 0.0, 1.0, 0.0];
    rawimage.camera_profiles[0].reduction_matrix[0] = Some(provided.clone());
    let data = write_dng(&rawimage, |_| {})?;

    // ReductionMatrix1 and 2 belong to ColorMatrix1 (A) and ColorMatrix2 (D65)
    let tiff = GenericTiffReader::new_with_buffer(&data, 0, 0, None)?;
    let illuminant = |tag| tiff.root_ifd().get_entry(tag).map(|entry| entry.force_u16(0));
    assert_eq!(illuminant(DngTag::CalibrationIlluminant1), Some(u16::from(Illuminant::A)));
    assert_eq!(illuminant(DngTag::CalibrationIlluminant2), Some(u16::from(Illuminant::D65)));
    let count = |tag| tiff.root_ifd().get_entry(tag).map(|entry| entry.count());
    assert_eq!((count(DngTag::ReductionMatrix1), count(DngTag::ReductionMatrix2)), (Some(12), Some(12)));

    let decoded = decode_dng(&data)?;
    let profile = decoded.primary_camera_profile().ok_or("no camera profile")?;
    assert_eq!(profile.illuminant(0), Illuminant::A);
    assert_eq!(profile.reduction_matrix[0], Some(provided));
    let calculated = rawimage.camera_profiles[0].calc_reduction_matrix().ok_or("no reduction matrix")?;
    let read = profile.reduction_matrix[1].as_ref().ok_or("ReductionMatrix2 missing")?;
    for (read, expected) in read.iter().zip(calculated.as_flattened()) {
      assert!((read - expected).abs() < 1e-4, "{:?} != {:?}", read, calculated);
    }
    // Decoded matrices are written again as they are
    assert_eq!(decoded.camera.plane_color.plane_count(), 4);
    assert_eq!(profile.reduction_matrices(), profile.reduction_matrix);
    let data = write_dng(&decoded, |_| {})?;
    let tiff = GenericTiffReader::new_with_buffer(&data, 0, 0, None)?;
    assert!(tiff.root_ifd().get_entry(DngTag::ReductionMatrix1).is_some());
    assert!(tiff.root_ifd().get_entry(DngTag::ReductionMatrix2).is_some());
    Ok(())
  }

  #[test]
  fn no_reduction_matrix_for_three_color_planes() -> TestResult {
    use crate::formats::tiff::reader::TiffReader;
    use crate::imgop::xyz::{Illuminant, XYZ_TO_SRGB_D65};

    let mut rawimage = synthetic_rawimage();
    let mut profile = CameraProfile::default();
    profile.calibration_illuminant[0] = Some(Illuminant::D65);
    profile.color_matrix[0] = Some(XYZ_TO_SRGB_D65.as_flattened().to_vec());
    // Not allowed for three color planes
    profile.reduction_matrix[0] = Some(vec![0.25; 9]);
    rawimage.camera_profiles = vec![profile];
    let data = write_dng(&rawimage, |_| {})?;
    let tiff = GenericTiffReader::new_with_buffer(&data, 0, 0, None)?;
    assert!(tiff.root_ifd().get_entry(DngTag::ColorMatrix1).is_some());
    assert!(tiff.root_ifd().get_entry(DngTag::ReductionMatrix1).is_none());
    let decoded = decode_dng(&data)?;
    assert!(decoded.camera_profiles[0].reduction_matrix.iter().all(Option::is_none));
    Ok(())
  }

  #[test]
  fn monochrome_lossy_conversion() -> TestResult {
    use crate::dng::convert::{ConvertParams, convert_raw_source};

    let mut rawimage = synthetic_rawimage();
    rawimage.photometric = RawPhotometricInterpretation::BlackIsZero;
    let black = [64_u32, 80, 96, 112];
    rawimage.blacklevel = BlackLevel::new(&black, 2, 2, 1);
    let source = RawSource::new_from_slice(&write_dng(&rawimage, |_| {})?);
    let params = ConvertParams::default()
      .with_compression(DngCompression::Lossy)
      .with_embedded(false)
      .with_preview(false)
      .with_thumbnail(false);
    let mut output = Cursor::new(Vec::new());
    convert_raw_source(&source, &mut output, "mono.dng", &params)?;

    // Lossy JPEG requires LinearRaw, a single plane is monochrome
    let mut decoded = decode_dng(output.get_ref())?;
    assert!(matches!(decoded.photometric, RawPhotometricInterpretation::LinearRaw));
    assert_eq!(decoded.cpp, 1);
    assert!(decoded.camera_profiles.is_empty());
    decoded.apply_scaling()?;
    let expected = synthetic_pixels().into_iter().enumerate().map(|(i, p)| {
      let black = black[(i / 16 % 2) * 2 + i % 2] as f32;
      ((p as f32 - black) / (4095.0 - black)).max(0.0)
    });
    for (i, (d, e)) in decoded.data.as_f32().iter().zip(expected).enumerate() {
      assert!((d - e).abs() < 0.005, "sample {}: decoded {}, expected {}", i, d, e);
    }
    Ok(())
  }

  #[test]
  fn integer_whitelevel_defaults_to_bits() -> TestResult {
    let data = write_dng(&synthetic_rawimage(), |ifd| ifd.remove_tag(TiffCommonTag::WhiteLevel))?;
    assert_eq!(decode_dng(&data)?.whitelevel.0, vec![u16::MAX as u32]);
    Ok(())
  }

  /// Synthetic DNG with a required FixBadPixelsConstant (DNG 1.3) in OpcodeList1
  /// and an optional one in OpcodeList2
  fn dng_with_opcode_lists() -> TestResult<Vec<u8>> {
    use crate::dng::opcodes::{FixBadPixelsConstant, Opcode, OpcodeList};

    let list = |flags| {
      OpcodeList::new(vec![Opcode::FixBadPixelsConstant(FixBadPixelsConstant {
        version: 0x01030000,
        flags,
        constant: 0,
        bayer_phase: 0,
      })])
    };
    let mut rawimage = synthetic_rawimage();
    rawimage.dng_opcodes_1 = Some(list(0));
    rawimage.dng_opcodes_2 = Some(list(1));
    write_dng(&rawimage, |_| {})
  }

  /// Raw IFD of the DNG in `data`
  fn raw_ifd(data: &[u8]) -> TestResult<std::sync::Arc<crate::formats::tiff::IFD>> {
    use crate::decoders::{Decoder, WellKnownIFD};

    Ok(
      dng_decoder(data)?
        .ifd(&RawSource::new_from_slice(data), &RawDecodeParams::default(), WellKnownIFD::Raw)?
        .ok_or("raw IFD not found")?,
    )
  }

  /// Synthetic image with an ActiveArea at an odd offset, a 2x2 pattern of
  /// black levels and differences of the columns and rows
  fn blacklevel_rawimage() -> RawImage {
    use crate::formats::tiff::SRational;
    use crate::imgop::{Dim2, Point, Rect};

    let mut rawimage = synthetic_rawimage();
    let active_area = Rect::new(Point::new(3, 1), Dim2::new(11, 13));
    rawimage.active_area = Some(active_area);
    let deltas = |count: usize| (0..count).map(|i| SRational::new(i as i32 % 5 - 2, 2)).collect();
    rawimage.blacklevel = BlackLevel::new(&[10_u32, 20, 30, 40], 2, 2, 1).with_deltas(deltas(11), deltas(13));
    rawimage
  }

  /// Write `rawimage` uncompressed as DNG with its ActiveArea
  fn write_dng_with_active_area(rawimage: &RawImage) -> TestResult<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      rawimage,
      CropMode::ActiveArea,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.close()?;
    Ok(buf.into_inner())
  }

  #[test]
  fn blacklevel_pattern_and_deltas_round_trip() -> TestResult {
    let rawimage = blacklevel_rawimage();
    let data = write_dng_with_active_area(&rawimage)?;
    // The DNG stores the pattern relative to the ActiveArea at (3, 1)
    let raw = raw_ifd(&data)?;
    let levels: Vec<u32> = (0..4)
      .map(|i| raw.get_entry(TiffCommonTag::BlackLevels).map_or(0, |e| e.force_u32(i)))
      .collect();
    assert_eq!(levels, [40, 30, 20, 10]);
    assert_eq!(raw.get_entry(DngTag::BlackLevelDeltaH).map(|e| e.count()), Some(11));
    assert_eq!(raw.get_entry(DngTag::BlackLevelDeltaV).map(|e| e.count()), Some(13));

    let decoded = decode_dng(&data)?;
    assert_eq!(decoded.active_area, rawimage.active_area);
    assert_eq!(decoded.blacklevel, rawimage.blacklevel);
    // The same linear values
    let (mut expected, mut decoded) = (rawimage, decoded);
    expected.apply_scaling()?;
    decoded.apply_scaling()?;
    assert_eq!(decoded.data.as_f32(), expected.data.as_f32());
    Ok(())
  }

  #[test]
  fn cfa_pattern_round_trip_with_active_area() -> TestResult {
    use crate::imgop::{Dim2, Point, Rect};

    // X-Trans pattern and an ActiveArea that starts at its position (2, 1),
    // where the rotation to the ActiveArea isn't its own inverse
    let mut camera = Camera::new();
    camera.cfa = CFA::new("GGRGGBGGBGGRBRGRBGGGBGGRGGRGGBRBGBRG");
    camera.clean_make = "DNGLab".into();
    camera.clean_model = "Synthetic".into();
    let photometric = RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(&camera));
    let mut rawimage = RawImage::new(
      camera,
      PixU16::new_with((0..24 * 24).map(|i| (i % 4096) as u16).collect(), 24, 24),
      1,
      [1.0, 1.0, 1.0, f32::NAN],
      photometric.clone(),
      Some(BlackLevel::new(&[0_u32], 1, 1, 1)),
      Some(WhiteLevel::new_bits(12, 1)),
      false,
    );
    rawimage.active_area = Some(Rect::new(Point::new(2, 1), Dim2::new(18, 18)));
    let decoded = decode_dng(&write_dng_with_active_area(&rawimage)?)?;
    assert_eq!(decoded.photometric, photometric);
    Ok(())
  }

  #[test]
  fn blacklevel_deltas_must_match_the_active_area() -> TestResult {
    use crate::formats::tiff::SRational;

    // Differences with a wrong count are ignored
    let data = write_dng(&synthetic_rawimage(), |ifd| {
      ifd.add_tag(DngTag::BlackLevelDeltaH, &[SRational::new(1, 1); 3][..]);
    })?;
    assert!(decode_dng(&data)?.blacklevel.delta_h.is_empty());
    // A BlackLevel that doesn't match BlackLevelRepeatDim is an error
    let data = write_dng(&synthetic_rawimage(), |ifd| {
      ifd.add_tag(DngTag::BlackLevelRepeatDim, [3_u16, 1]);
    })?;
    assert!(decode_dng(&data).is_err());
    Ok(())
  }

  #[test]
  fn virtual_raw_tags_keep_opcode_lists() -> TestResult {
    use crate::decoders::{Decoder, WellKnownIFD};

    let data = dng_with_opcode_lists()?;
    let raw = raw_ifd(&data)?;
    let tags = dng_decoder(&data)?
      .ifd(&RawSource::new_from_slice(&data), &RawDecodeParams::default(), WellKnownIFD::VirtualDngRawTags)?
      .ok_or("no virtual raw tags")?;
    for tag in [DngTag::OpcodeList1, DngTag::OpcodeList2] {
      let stored = raw.get_entry(tag).map(|entry| &entry.value);
      assert!(stored.is_some(), "{:?} is not stored", tag);
      assert_eq!(tags.get_entry(tag).map(|entry| &entry.value), stored, "{:?}", tag);
    }
    assert!(tags.get_entry(DngTag::OpcodeList3).is_none());
    Ok(())
  }

  /// Convert the DNG in `data` to DNG and return the raw IFD of the result
  fn convert_to_raw_ifd(data: &[u8], params: crate::dng::convert::ConvertParams) -> TestResult<std::sync::Arc<crate::formats::tiff::IFD>> {
    use crate::dng::convert::convert_raw_source;

    let params = params.with_preview(false).with_thumbnail(false);
    let mut output = Cursor::new(Vec::new());
    convert_raw_source(&RawSource::new_from_slice(data), &mut output, "synthetic.dng", &params)?;
    raw_ifd(&output.into_inner())
  }

  #[test]
  fn convert_does_not_copy_applied_opcode_lists() -> TestResult {
    use crate::dng::DngVersion;
    use crate::dng::convert::ConvertParams;

    let data = dng_with_opcode_lists()?;
    let source = raw_ifd(&data)?;
    let convert = |max_backward_version| convert_to_raw_ifd(&data, ConvertParams::default().with_max_dng_backward_version(max_backward_version));
    let value = |ifd: &crate::formats::tiff::IFD, tag| ifd.get_entry(tag).map(|entry| entry.value.clone());

    // Both lists are stored unchanged
    let raw = convert(DngVersion::V1_4)?;
    assert_eq!(value(&raw, DngTag::OpcodeList1), value(&source, DngTag::OpcodeList1));
    assert_eq!(value(&raw, DngTag::OpcodeList2), value(&source, DngTag::OpcodeList2));

    // The required DNG 1.3 opcode can't be stored with DNGBackwardVersion 1.2, so
    // OpcodeList1 is applied and must not be copied from the source
    let raw = convert(DngVersion::V1_2)?;
    assert_eq!(value(&raw, DngTag::OpcodeList1), None);
    assert_eq!(value(&raw, DngTag::OpcodeList2), value(&source, DngTag::OpcodeList2));
    Ok(())
  }

  #[test]
  fn convert_copies_cfa_tags_only_for_cfa_data() -> TestResult {
    use crate::dng::convert::ConvertParams;

    let data = write_dng(&synthetic_rawimage(), |ifd| ifd.add_tag(DngTag::BayerGreenSplit, 500_u32))?;
    let value = |ifd: &crate::formats::tiff::IFD| ifd.get_entry(DngTag::BayerGreenSplit).map(|entry| entry.value.clone());
    let source = raw_ifd(&data)?;
    assert!(value(&source).is_some());

    let raw = convert_to_raw_ifd(&data, ConvertParams::default())?;
    assert_eq!(value(&raw), value(&source));

    // Lossy JPEG compression requires demosaiced image data
    let raw = convert_to_raw_ifd(&data, ConvertParams::default().with_compression(DngCompression::Lossy))?;
    assert_eq!(value(&raw), None);
    Ok(())
  }

  /// Nonlinear LinearizationTable with fewer entries than the synthetic pixel values (0..256)
  fn linearization_table() -> Vec<u16> {
    (0..200_u32).map(|i| (i * i / 10) as u16).collect()
  }

  /// Synthetic DNG with a LinearizationTable
  fn dng_with_linearization_table() -> TestResult<Vec<u8>> {
    let mut rawimage = synthetic_rawimage();
    rawimage.linearization_table = Some(linearization_table());
    write_dng(&rawimage, |_| {})
  }

  #[test]
  fn linearization_table_is_not_applied_on_decode() -> TestResult {
    let mut rawimage = synthetic_rawimage();
    rawimage.bps = 12;
    let data = write_dng_with(&rawimage, DngCompression::Lossless, |ifd| {
      ifd.add_tag(DngTag::LinearizationTable, &linearization_table()[..])
    })?;
    let decoded = decode_dng(&data)?;
    assert_eq!(decoded.bps, 12);
    assert_eq!(decoded.linearization_table, Some(linearization_table()));
    assert_eq!(integer_data(decoded), Some(synthetic_pixels()));
    Ok(())
  }

  #[test]
  fn apply_scaling_applies_linearization_table() -> TestResult {
    let decoded = decode_dng(&dng_with_linearization_table()?)?;
    let whitelevel = decoded.whitelevel.0[0] as f32;
    let mut scaled = decoded.clone();
    scaled.apply_scaling()?;
    assert_eq!(scaled.linearization_table, None);

    let table = linearization_table();
    let last = table.len() - 1;
    for (stored, value) in synthetic_pixels().into_iter().zip(float_data(scaled.clone())) {
      // Dithering spreads a value over a quarter of the distance to its neighbour entries
      let index = (stored as usize).min(last);
      let lower = table[index.saturating_sub(1)] as f32;
      let upper = table[(index + 1).min(last)] as f32;
      let spread = (upper - lower + 2.0) / 4.0 + 1.0;
      let linear = value * whitelevel;
      assert!(
        (linear - table[index] as f32).abs() <= spread,
        "stored {} is {} after scaling, expected {} +/- {}",
        stored,
        linear,
        table[index],
        spread
      );
    }

    // Dithering is deterministic
    let mut again = decoded;
    again.apply_scaling()?;
    assert_eq!(float_data(again), float_data(scaled));
    Ok(())
  }

  #[test]
  fn linearization_table_roundtrip() -> TestResult {
    let decoded = decode_dng(&dng_with_linearization_table()?)?;
    let data = write_dng(&decoded, |_| {})?;
    let raw = raw_ifd(&data)?;
    assert_eq!(
      raw.get_entry(DngTag::LinearizationTable).map(|entry| entry.value.clone()),
      Some(Value::Short(linearization_table()))
    );
    let decoded_again = decode_dng(&data)?;
    assert_eq!(decoded_again.linearization_table, Some(linearization_table()));
    assert_eq!(integer_data(decoded_again), Some(synthetic_pixels()));
    Ok(())
  }

  #[test]
  fn convert_keeps_linearization_table_at_stage1() -> TestResult {
    use crate::dng::convert::ConvertParams;

    let data = dng_with_linearization_table()?;
    let table = |raw: &crate::formats::tiff::IFD| raw.get_entry(DngTag::LinearizationTable).map(|entry| entry.value.clone());

    // The image data is written as stored, so the table is required
    let raw = convert_to_raw_ifd(&data, ConvertParams::default())?;
    assert_eq!(table(&raw), Some(Value::Short(linearization_table())));

    // The table is applied by scaling
    let raw = convert_to_raw_ifd(&data, ConvertParams::default().with_apply_scaling(true))?;
    assert_eq!(table(&raw), None);
    Ok(())
  }

  #[test]
  fn opcode_list1_runs_before_linearization() -> TestResult {
    use crate::dng::opcodes::{FixBadPixelsConstant, Opcode, OpcodeList, OpcodeStage};

    // The bad pixel constant is a stored value, the table maps it to a different value
    let constant = 7;
    assert_ne!(linearization_table()[constant], constant as u16);
    let mut rawimage = synthetic_rawimage();
    rawimage.linearization_table = Some(linearization_table());
    rawimage.dng_opcodes_1 = Some(OpcodeList::new(vec![Opcode::FixBadPixelsConstant(FixBadPixelsConstant {
      version: 0x01030000,
      flags: 0,
      constant: constant as u32,
      bayer_phase: 0,
    })]));
    let mut decoded = decode_dng(&write_dng(&rawimage, |_| {})?)?;
    decoded.apply_opcode_list(OpcodeStage::List1)?;

    let pixels = synthetic_pixels();
    let fixed = integer_data(decoded.clone()).ok_or("expected integer data")?;
    for (i, (fixed, stored)) in fixed.iter().zip(&pixels).enumerate() {
      if *stored == constant as u16 {
        assert_ne!(fixed, stored, "bad pixel {} is not fixed", i);
      } else {
        assert_eq!(fixed, stored, "pixel {} is changed", i);
      }
    }
    decoded.apply_scaling()?;
    assert_eq!(decoded.linearization_table, None);
    Ok(())
  }

  /// Write `rawimage` uncompressed as DNG with the maximum DNGBackwardVersion `max_backward`
  fn write_dng_max_backward(rawimage: &RawImage, max_backward: DngVersionNumber) -> TestResult<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, max_backward)?;
    dng.load_base_tags(rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.close()?;
    Ok(buf.into_inner())
  }

  /// Camera profile with three slots and all other values set, the values are exact in DNG rationals
  fn full_camera_profile(name: &str) -> CameraProfile {
    use crate::imgop::xyz::Illuminant;

    let matrix = |f: f32| (0..9).map(|i| (i as f32 - 4.0) * 0.25 * f).collect::<Vec<f32>>();
    let mut profile = CameraProfile {
      name: Some(name.into()),
      calibration_signature: Some("com.dnglab.test".into()),
      copyright: Some("Copyright © DNGLab".into()),
      embed_policy: Some(ProfileEmbedPolicy::EmbedIfUsed),
      group_name: Some("Group".into()),
      hue_sat_map_dims: Some([2, 2, 1]),
      hue_sat_map_encoding: Some(1),
      look_table_dims: Some([2, 1, 2]),
      look_table_data: Some((0..12).map(|i| i as f32 / 8.0).collect()),
      look_table_encoding: Some(0),
      tone_curve: Some(vec![0.0, 0.0, 0.5, 0.25, 1.0, 1.0]),
      baseline_exposure_offset: Some(-0.5),
      default_black_render: Some(DefaultBlackRender::None),
      dynamic_range: Some(ProfileDynamicRange {
        version: 1,
        dynamic_range: 1,
        hint_max_output_value: 4.0,
      }),
      rgb_tables: Some(RgbTables {
        composite_method: 0,
        tables: vec![RgbTable {
          semantic_name: None,
          divisions: 2,
          gamma_encoding: 1,
          color_primaries: 0,
          gamut_extension: 1,
          data: TableData::U16((0..24).map(|v| v * 2000).collect()),
        }],
      }),
      gain_table_map: Some(GainTableMap {
        points: [1, 1, 4],
        spacing: [1.0, 1.0],
        origin: [0.0, 0.0],
        input_weights: [0.25, 0.5, 0.25, 0.0, 0.0],
        gamma: 1.0,
        gain_min: 1.0,
        gain_max: 1.0,
        gains: GainData::F32(vec![1.0, 1.5, 2.0, 2.5]),
      }),
      ..Default::default()
    };
    for (slot, illuminant) in [Illuminant::A, Illuminant::D65, Illuminant::Other].into_iter().enumerate() {
      profile.calibration_illuminant[slot] = Some(illuminant);
      profile.color_matrix[slot] = Some(matrix(slot as f32 + 1.0));
      profile.forward_matrix[slot] = Some(matrix(0.5));
      profile.hue_sat_map_data[slot] = Some((0..12).map(|i| i as f32 * 0.5).collect());
    }
    profile.illuminant_data[2] = Some(IlluminantData::Spectral {
      min_lambda: 380.0,
      lambda_spacing: 10.0,
      values: vec![0.5, 1.0, 1.5],
    });
    profile
  }

  /// Synthetic image with a primary and two extra camera profiles and calibration data
  fn synthetic_rawimage_with_profiles() -> RawImage {
    let mut rawimage = synthetic_rawimage();
    let mut minimal = CameraProfile {
      name: Some("Minimal".into()),
      ..Default::default()
    };
    minimal.color_matrix[0] = Some(vec![1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    rawimage.camera_profiles = vec![full_camera_profile("Primary"), full_camera_profile("Extra"), minimal];
    rawimage.camera_calibration = CameraCalibration {
      matrices: [Some(vec![1.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 1.0]), None, Some(vec![2.0; 9])],
      signature: Some("com.dnglab.test".into()),
    };
    rawimage.analog_balance = Some(vec![1.0, 0.5, 2.0]);
    rawimage.as_shot_profile_name = Some("Extra".into());
    rawimage
  }

  /// ProfileGainTableMap of the raw IFD is written from RawImage
  #[test]
  fn gain_table_map_roundtrip() -> TestResult {
    use crate::camera_profile::{GainData, GainTableMap};
    use crate::formats::tiff::reader::TiffReader;

    let mut rawimage = synthetic_rawimage();
    let map = GainTableMap {
      points: [2, 3, 2],
      spacing: [1.0, 0.5],
      origin: [0.0, 0.0],
      input_weights: [0.25, 0.5, 0.25, 0.0, 0.0],
      gamma: 1.0,
      gain_min: 1.0,
      gain_max: 1.0,
      gains: GainData::F32((0..12).map(|i| 1.0 + i as f32 / 8.0).collect()),
    };
    rawimage.gain_table_map = Some(map.clone());
    let data = write_dng(&rawimage, |_| {})?;
    let tiff = GenericTiffReader::new_with_buffer(&data, 0, 0, None)?;
    let raw_ifd = tiff.find_ifds_with_tag(TiffCommonTag::CFAPattern)[0];
    assert!(raw_ifd.get_entry(DngTag::ProfileGainTableMap).is_some());
    assert_eq!(decode_dng(&data)?.gain_table_map, Some(map));
    Ok(())
  }

  #[test]
  fn camera_profiles_roundtrip() -> TestResult {
    use crate::formats::tiff::reader::TiffReader;

    let rawimage = synthetic_rawimage_with_profiles();
    let data = write_dng(&rawimage, |_| {})?;
    let tiff = GenericTiffReader::new_with_buffer(&data, 0, 0, None)?;
    assert_eq!(tiff.root_ifd().get_entry(DngTag::ExtraCameraProfiles).map(|entry| entry.count()), Some(2));

    let decoded = decode_dng(&data)?;
    assert_eq!(decoded.camera_profiles, rawimage.camera_profiles);
    assert_eq!(decoded.camera_calibration, rawimage.camera_calibration);
    assert_eq!(decoded.analog_balance, rawimage.analog_balance);
    assert_eq!(decoded.as_shot_profile_name.as_deref(), Some("Extra"));
    assert_eq!(decoded.as_shot_camera_profile_index(), Some(1));
    Ok(())
  }

  #[test]
  fn camera_profiles_survive_dng_conversion() -> TestResult {
    use crate::dng::convert::{ConvertParams, convert_raw_source};

    let rawimage = synthetic_rawimage_with_profiles();
    let source = RawSource::new_from_slice(&write_dng(&rawimage, |_| {})?);
    let params = ConvertParams::default().with_embedded(false).with_preview(false).with_thumbnail(false);
    let mut output = Cursor::new(Vec::new());
    convert_raw_source(&source, &mut output, "profiles.dng", &params)?;

    let decoded = decode_dng(output.get_ref())?;
    assert_eq!(decoded.camera_profiles, rawimage.camera_profiles);
    assert_eq!(decoded.camera_calibration, rawimage.camera_calibration);
    assert_eq!(decoded.analog_balance, rawimage.analog_balance);
    assert_eq!(decoded.as_shot_profile_name, rawimage.as_shot_profile_name);
    Ok(())
  }

  #[test]
  fn dcp_replaces_primary_camera_profile_in_conversion() -> TestResult {
    use crate::dng::convert::{ConvertParams, convert_raw_source};
    use crate::dng::dcp::CameraProfileFile;

    let dcp = |name: &str| CameraProfileFile {
      unique_camera_model: Some("DNGLab Synthetic".into()),
      profile: full_camera_profile(name),
    };
    let rawimage = synthetic_rawimage_with_profiles();
    let source = RawSource::new_from_slice(&write_dng(&rawimage, |_| {})?);
    let params = ConvertParams::default()
      .with_embedded(false)
      .with_preview(false)
      .with_thumbnail(false)
      .with_dcp(Some(dcp("DCP")))
      .with_extra_dcp(vec![dcp("Extra DCP 1"), dcp("Extra DCP 2")]);
    let mut output = Cursor::new(Vec::new());
    convert_raw_source(&source, &mut output, "dcp.dng", &params)?;

    // The extra profiles of the DNG are kept, the extra DCPs follow
    let decoded = decode_dng(output.get_ref())?;
    let names: Vec<_> = decoded.camera_profiles.iter().map(|profile| profile.name.as_deref()).collect();
    assert_eq!(names, [Some("DCP"), Some("Extra"), Some("Minimal"), Some("Extra DCP 1"), Some("Extra DCP 2")]);
    assert_eq!(decoded.camera_profiles[0], full_camera_profile("DCP"));
    // The DCP is the as-shot profile, the calibration of the camera is kept
    assert_eq!(decoded.as_shot_profile_name, None);
    assert_eq!(decoded.camera_calibration, rawimage.camera_calibration);

    // A DCP with the embed policy "embed never" is not embedded
    let mut never = dcp("Never");
    never.profile.embed_policy = Some(ProfileEmbedPolicy::EmbedNever);
    let params = params.with_extra_dcp(vec![never]);
    assert!(convert_raw_source(&source, &mut Cursor::new(Vec::new()), "dcp.dng", &params).is_err());
    Ok(())
  }

  #[test]
  fn custom_illuminant_requires_dng_1_6_reader() -> TestResult {
    use crate::dng::DNG_VERSION_V1_6;
    use crate::imgop::xyz::Illuminant;

    let mut rawimage = synthetic_rawimage();
    let mut profile = CameraProfile::default();
    profile.calibration_illuminant[0] = Some(Illuminant::Other);
    profile.illuminant_data[0] = Some(IlluminantData::Xy { x: 0.3127, y: 0.329 });
    profile.color_matrix[0] = Some(vec![1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    rawimage.camera_profiles = vec![profile.clone()];

    let data = write_dng_max_backward(&rawimage, DNG_VERSION_V1_6)?;
    assert_eq!(dng_decoder(&data)?.dng_backward_version(), Some(DNG_VERSION_V1_6));
    let decoded = decode_dng(&data)?;
    assert_eq!(decoded.camera_profiles, vec![profile]);
    // The custom illuminant is not treated as D65
    assert_eq!(decoded.best_color_matrix().map(|(illuminant, _)| illuminant), Some(Illuminant::Other));

    // Readers before DNG 1.6 get the nearest standard illuminant
    let data = write_dng_max_backward(&rawimage, DNG_VERSION_V1_4)?;
    assert!(dng_decoder(&data)?.dng_backward_version() < Some(DNG_VERSION_V1_6));
    let decoded = decode_dng(&data)?;
    assert_eq!(decoded.camera_profiles[0].illuminant(0), Illuminant::D65);
    assert_eq!(decoded.camera_profiles[0].illuminant_data[0], None);
    Ok(())
  }

  #[test]
  fn missing_calibration_illuminant_is_unknown() -> TestResult {
    use crate::imgop::xyz::Illuminant;

    let mut rawimage = synthetic_rawimage();
    let mut profile = CameraProfile::default();
    profile.color_matrix[0] = Some(vec![1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    rawimage.camera_profiles = vec![profile];
    let decoded = decode_dng(&write_dng(&rawimage, |_| {})?)?;
    // The only matrix is used as it is
    assert_eq!(decoded.best_color_matrix().map(|(illuminant, _)| illuminant), Some(Illuminant::Unknown));
    Ok(())
  }

  /// 8-bit transparency mask of the synthetic image
  fn transparency_mask() -> MaskImage {
    MaskImage::new(16, 16, 8, RawImageData::Integer((0..256).map(|i| (i * 7 % 256) as u16).collect()))
  }

  /// 16-bit semantic mask of half resolution and a cropped float mask
  fn semantic_masks() -> Vec<SemanticMask> {
    vec![
      SemanticMask {
        name: "sky".into(),
        instance_id: None,
        sub_area: None,
        image: MaskImage::new(8, 8, 16, RawImageData::Integer((0..64).map(|i| i * 1000).collect())),
      },
      SemanticMask {
        name: "skin".into(),
        instance_id: Some("person_a".into()),
        sub_area: Some([2, 3, 8, 8]),
        image: MaskImage::new(4, 2, 32, RawImageData::Float(vec![0.0, 0.25, 0.5, 1.0, 1.0, 0.5, 0.25, 0.0])),
      },
    ]
  }

  fn masked_rawimage() -> RawImage {
    let mut rawimage = synthetic_rawimage();
    rawimage.transparency_mask = Some(transparency_mask());
    rawimage.semantic_masks = semantic_masks();
    rawimage
  }

  /// Write `rawimage` uncompressed with DNGVersion `version` and the maximum DNGBackwardVersion `max_backward_version`
  fn write_dng_versions(rawimage: &RawImage, version: DngVersionNumber, max_backward_version: DngVersionNumber) -> TestResult<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new_with_version(&mut buf, version, max_backward_version)?;
    dng.load_base_tags(rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.close()?;
    Ok(buf.into_inner())
  }

  #[test]
  fn masks_roundtrip() -> TestResult {
    let rawimage = masked_rawimage();
    for compression in [DngCompression::Uncompressed, DngCompression::Lossless] {
      let decoded = decode_dng(&write_dng_with(&rawimage, compression, |_| {})?)?;
      assert_eq!(decoded.transparency_mask, rawimage.transparency_mask, "{:?}", compression);
      assert_eq!(decoded.semantic_masks, rawimage.semantic_masks, "{:?}", compression);
    }
    // Masks are image data, a dummy decode skips them
    let data = write_dng(&rawimage, |_| {})?;
    let source = RawSource::new_from_slice(&data);
    let dummy = crate::get_decoder(&source)?.raw_image(&source, &RawDecodeParams::default(), true)?;
    assert!(dummy.transparency_mask.is_none() && dummy.semantic_masks.is_empty());
    Ok(())
  }

  #[test]
  fn masks_and_dng_versions() -> TestResult {
    // A transparency mask requires DNGBackwardVersion 1.4, semantic masks are optional to read
    let backward_version =
      |rawimage: &RawImage| -> TestResult<Option<DngVersionNumber>> { Ok(dng_decoder(&write_dng(rawimage, |_| {})?)?.dng_backward_version()) };
    let mut rawimage = synthetic_rawimage();
    let without_masks = backward_version(&rawimage)?;
    assert!(without_masks < Some(DNG_VERSION_V1_4));
    rawimage.semantic_masks = semantic_masks();
    assert_eq!(backward_version(&rawimage)?, without_masks);
    rawimage.transparency_mask = Some(transparency_mask());
    assert_eq!(backward_version(&rawimage)?, Some(DNG_VERSION_V1_4));

    // Masks that the versions don't allow are not written
    let rawimage = masked_rawimage();
    let decoded = decode_dng(&write_dng_versions(&rawimage, DNG_VERSION_V1_7_1, DNG_VERSION_V1_1)?)?;
    assert!(decoded.transparency_mask.is_none());
    assert_eq!(decoded.semantic_masks, rawimage.semantic_masks);
    let decoded = decode_dng(&write_dng_versions(&rawimage, DNG_VERSION_V1_4, DNG_VERSION_V1_4)?)?;
    assert_eq!(decoded.transparency_mask, rawimage.transparency_mask);
    assert!(decoded.semantic_masks.is_empty());
    Ok(())
  }

  /// DNG of the synthetic image with an extra IFD of NewSubFileType `subtype`
  /// holding `mask`, `modify` can change the extra IFD
  fn write_dng_with_mask(
    subtype: u32,
    mask: &MaskImage,
    photometric: PhotometricInterpretation,
    modify: impl FnOnce(&mut DirectoryWriter),
  ) -> TestResult<Vec<u8>> {
    let rawimage = synthetic_rawimage();
    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(&rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    let mut frame = dng.subframe(subtype);
    frame.mask_image(mask, photometric)?;
    modify(frame.ifd_mut());
    frame.finalize()?;
    dng.close()?;
    Ok(buf.into_inner())
  }

  #[test]
  fn invalid_masks_are_ignored() -> TestResult {
    let transparency = |mask: &MaskImage, photometric| -> TestResult<Option<MaskImage>> {
      Ok(decode_dng(&write_dng_with_mask(4, mask, photometric, |_| {})?)?.transparency_mask)
    };
    let mask = transparency_mask();
    assert_eq!(transparency(&mask, PhotometricInterpretation::TransparencyMask)?, Some(mask.clone()));
    // Wrong PhotometricInterpretation
    assert_eq!(transparency(&mask, PhotometricInterpretation::BlackIsZero)?, None);
    // Not the size of the raw image
    let small = MaskImage::new(8, 16, 8, RawImageData::Integer(vec![255; 8 * 16]));
    assert_eq!(transparency(&small, PhotometricInterpretation::TransparencyMask)?, None);

    let semantic = |modify: &dyn Fn(&mut DirectoryWriter)| -> TestResult<Vec<SemanticMask>> {
      let image = MaskImage::new(4, 2, 8, RawImageData::Integer(vec![0, 64, 128, 255, 255, 128, 64, 0]));
      Ok(decode_dng(&write_dng_with_mask(0x10004, &image, PhotometricInterpretation::PhotometricMask, modify)?)?.semantic_masks)
    };
    // SemanticName is required
    assert!(semantic(&|_| {})?.is_empty());
    let masks = semantic(&|ifd| ifd.add_tag(DngTag::SemanticName, "sky"))?;
    assert_eq!((masks.len(), masks[0].name.as_str(), masks[0].sub_area), (1, "sky", None));
    // A MaskSubArea that the mask exceeds is ignored, the mask is kept
    for (area, valid) in [([2, 3, 8, 8], true), ([7, 3, 8, 8], false), ([2, 5, 8, 8], false)] {
      let masks = semantic(&|ifd| {
        ifd.add_tag(DngTag::SemanticName, "sky");
        ifd.add_tag(DngTag::MaskSubArea, &area[..]);
      })?;
      assert_eq!(masks[0].sub_area, valid.then_some(area), "{:?}", area);
    }
    Ok(())
  }
}
