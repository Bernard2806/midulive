//! Texto de AppKit: cadenas con atributos y fuentes.

use crate::cf::nsdict;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSColor, NSFont, NSFontAttributeName, NSFontDescriptor, NSFontFeatureSelectorIdentifierKey,
    NSFontFeatureSettingsAttribute, NSFontFeatureTypeIdentifierKey, NSForegroundColorAttributeName,
};
use objc2_foundation::{NSArray, NSAttributedString, NSNumber, NSString};

/// `text` con la fuente `font` y el color sRGB `rgb` (0xRRGGBB).
pub fn attributed(text: &str, font: &NSFont, rgb: u32) -> Retained<NSAttributedString> {
    let channel = |shift: u32| ((rgb >> shift) & 0xFF) as f64 / 255.0;
    objc2::rc::autoreleasepool(|_| {
        // SAFETY: claves constantes del framework con los tipos de valor que
        // documentan (NSFont y NSColor).
        unsafe {
            let color = NSColor::colorWithSRGBRed_green_blue_alpha(channel(16), channel(8), channel(0), 1.0);
            let attrs = nsdict(&[(NSFontAttributeName, font), (NSForegroundColorAttributeName, &color)]);
            NSAttributedString::initWithString_attributes(NSAttributedString::alloc(), &NSString::from_str(text), Some(&attrs))
        }
    })
}

/// El descriptor con cifras tabulares (kNumberSpacingType → kMonospacedNumbersSelector).
pub fn tabular_digits(descriptor: &NSFontDescriptor) -> Retained<NSFontDescriptor> {
    let (kind, selector) = (NSNumber::new_i64(6), NSNumber::new_i64(0));
    objc2::rc::autoreleasepool(|_| {
        // SAFETY: claves constantes del framework con los tipos de valor que
        // documentan (NSNumber y NSArray de diccionarios).
        unsafe {
            let feature = nsdict(&[(NSFontFeatureTypeIdentifierKey, &kind), (NSFontFeatureSelectorIdentifierKey, &selector)]);
            let features = NSArray::from_retained_slice(&[feature]);
            let attrs = nsdict(&[(NSFontFeatureSettingsAttribute, &features)]);
            descriptor.fontDescriptorByAddingAttributes(&attrs)
        }
    })
}
