#pragma once
#import "ENRMUIKit.h"

NS_ASSUME_NONNULL_BEGIN

/// The line boxes `range` covers in `textView`, in window coordinates: one rect per line.
/// Empty when the range is not inside the text or has no glyphs.
NSArray<NSValue *> *ENRMSpanLineRects(ENRMPlatformTextView *textView, NSRange range);

/// JSON for the `lines` field of `onRequestSpanRectsResult`: an array of [x, y, width, height].
NSString *ENRMSpanRectsJSON(NSArray<NSValue *> *rects);

NS_ASSUME_NONNULL_END
