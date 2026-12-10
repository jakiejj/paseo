#pragma once
#import "ENRMUIKit.h"

NS_ASSUME_NONNULL_BEGIN

/// Finds the zero-based match in actual rendered text, allowing whitespace runs. Case-sensitive, as
/// the app's web matching is, so both count the same occurrences.
NSRange ENRMFindQuote(NSString *text, NSString *quote, NSInteger occurrence);

/// The line boxes `range` covers in `textView`, relative to the Markdown host: one rect per line.
/// Empty when the range is not inside the text or has no glyphs.
NSArray<NSArray<NSNumber *> *> *ENRMSpanLineRects(ENRMPlatformTextView *textView, NSRange range, RCTUIView *coordinateView);

/// The line boxes of the `occurrence`th match of `quote` in the text of `segments`, relative to
/// `coordinateView`. Segments are read in order, nested text views included; a drawn code pane
/// adds its code so a match inside it still counts, but has no line boxes.
NSArray<NSArray<NSNumber *> *> *ENRMQuoteLineRects(NSArray<RCTUIView *> *segments, NSString *quote, NSInteger occurrence,
                                                   RCTUIView *coordinateView);

/// The selected text of `textView` (link pills expanded, as the edit menu's items read it) and the box around its
/// line boxes in window coordinates. Empty text and `CGRectZero` when nothing with glyphs is selected.
NSString *ENRMSelectionInWindow(ENRMPlatformTextView *textView, RCTUIView *coordinateView, CGRect *windowRect);

#if !TARGET_OS_OSX
/// The frame of the system edit menu (Copy, Look Up, Share) on screen, in `anchor`'s window coordinates, or
/// `CGRectNull` when none is found. UIKit has no API for the menu's frame, so this looks for its views by class name
/// (`_UIEditMenu…`, iOS 16+) in the windows of `anchor`'s scene; callers predict the menu's place when it is null.
CGRect ENRMEditMenuFrameInWindow(UIView *anchor);
#endif

/// JSON for the `lines` field of `onRequestSpanRectsResult`: an array of [x, y, width, height, lineRight].
NSString *ENRMSpanRectsJSON(NSArray<NSArray<NSNumber *> *> *rects);

NS_ASSUME_NONNULL_END
