#pragma once
#import "ENRMUIKit.h"

NS_ASSUME_NONNULL_BEGIN

/// Finds the zero-based match in actual rendered text, allowing whitespace runs.
NSRange ENRMFindQuote(NSString *text, NSString *quote, NSInteger occurrence);

/// The line boxes `range` covers in `textView`, relative to the Markdown host: one rect per line.
/// Empty when the range is not inside the text or has no glyphs.
NSArray<NSArray<NSNumber *> *> *ENRMSpanLineRects(ENRMPlatformTextView *textView, NSRange range, RCTUIView *coordinateView);

/// JSON for the `lines` field of `onRequestSpanRectsResult`: an array of [x, y, width, height, lineRight].
NSString *ENRMSpanRectsJSON(NSArray<NSArray<NSNumber *> *> *rects);

NS_ASSUME_NONNULL_END
