#import "ENRMSpanRects.h"
#import "ENRMLinkPillText.h"

NSRange ENRMFindQuote(NSString *text, NSString *quote, NSInteger occurrence)
{
  NSCharacterSet *whitespace = NSCharacterSet.whitespaceAndNewlineCharacterSet;
  NSArray<NSString *> *parts = [quote componentsSeparatedByCharactersInSet:whitespace];
  NSMutableArray<NSString *> *words = [NSMutableArray array];
  for (NSString *part in parts) {
    if (part.length > 0)
      [words addObject:[NSRegularExpression escapedPatternForString:part]];
  }
  if (words.count == 0 || occurrence < 0)
    return NSMakeRange(NSNotFound, 0);

  NSString *pattern = [words componentsJoinedByString:@"\\s+"];
  NSRegularExpression *regex = [NSRegularExpression regularExpressionWithPattern:pattern options:0 error:NULL];
  NSArray<NSTextCheckingResult *> *matches = [regex matchesInString:text options:0 range:NSMakeRange(0, text.length)];
  return (NSUInteger)occurrence < matches.count ? matches[(NSUInteger)occurrence].range : NSMakeRange(NSNotFound, 0);
}

NSArray<NSArray<NSNumber *> *> *ENRMSpanLineRects(ENRMPlatformTextView *textView, NSRange range, RCTUIView *coordinateView)
{
  NSLayoutManager *layout = textView.layoutManager;
  NSTextContainer *container = textView.textContainer;
  if (!layout || !container || range.length == 0 || range.location == NSNotFound ||
      NSMaxRange(range) > textView.textStorage.length) {
    return @[];
  }

  [layout ensureLayoutForTextContainer:container];
  NSRange glyphs = [layout glyphRangeForCharacterRange:range actualCharacterRange:NULL];
  UIEdgeInsets inset = textView.textContainerInset;
  NSMutableArray<NSArray<NSNumber *> *> *rects = [NSMutableArray array];
  [layout enumerateLineFragmentsForGlyphRange:glyphs
                                   usingBlock:^(CGRect lineRect, CGRect usedRect, NSTextContainer *lineContainer,
                                                NSRange lineGlyphs, BOOL *stop) {
                                     NSRange part = NSIntersectionRange(lineGlyphs, glyphs);
                                     if (part.length == 0)
                                       return;
                                     CGRect span = [layout boundingRectForGlyphRange:part inTextContainer:container];
                                     CGRect box = CGRectMake(span.origin.x + inset.left, usedRect.origin.y + inset.top,
                                                             span.size.width, usedRect.size.height);
                                     // Measure painted glyphs with the same bounds API as the span.
                                     // Whitespace and line-fragment padding do not occupy chip space.
                                     NSRange painted = [layout characterRangeForGlyphRange:lineGlyphs actualGlyphRange:NULL];
                                     NSString *text = textView.textStorage.string;
                                     while (painted.length > 0 &&
                                            [NSCharacterSet.whitespaceAndNewlineCharacterSet characterIsMember:
                                                [text characterAtIndex:NSMaxRange(painted) - 1]])
                                       painted.length--;
                                     NSRange paintedGlyphs = [layout glyphRangeForCharacterRange:painted actualCharacterRange:NULL];
                                     CGRect paintedBox = [layout boundingRectForGlyphRange:paintedGlyphs inTextContainer:container];
                                     CGRect relativeBox = [textView convertRect:box toView:coordinateView];
                                     CGPoint lineEnd = [textView convertPoint:CGPointMake(CGRectGetMaxX(paintedBox) + inset.left, box.origin.y)
                                                                         toView:coordinateView];
                                     [rects addObject:@[ @(relativeBox.origin.x), @(relativeBox.origin.y),
                                                        @(relativeBox.size.width), @(relativeBox.size.height), @(lineEnd.x) ]];
                                   }];
  return rects;
}

/// Appends the text under `view` in reading order, recording where each text view's text starts.
static void ENRMCollectSpanText(RCTUIView *view, NSMutableString *text, NSMutableArray<ENRMPlatformTextView *> *views,
                                NSMutableArray<NSValue *> *ranges)
{
  NSString *part = nil;
  ENRMPlatformTextView *textView = nil;
  SEL codeSelector = NSSelectorFromString(@"attributedCode");
  if ([view isKindOfClass:[ENRMPlatformTextView class]]) {
    textView = (ENRMPlatformTextView *)view;
    part = textView.textStorage.string ?: @"";
  } else if ([view respondsToSelector:codeSelector]) {
    id code = [view valueForKey:@"attributedCode"];
    part = [code isKindOfClass:[NSAttributedString class]] ? ((NSAttributedString *)code).string : @"";
  }
  if (part) {
    if (text.length > 0)
      [text appendString:@"\n"];
    if (textView) {
      [views addObject:textView];
      [ranges addObject:[NSValue valueWithRange:NSMakeRange(text.length, part.length)]];
    }
    [text appendString:part];
    return;
  }
  for (RCTUIView *child in view.subviews) {
    ENRMCollectSpanText(child, text, views, ranges);
  }
}

NSArray<NSArray<NSNumber *> *> *ENRMQuoteLineRects(NSArray<RCTUIView *> *segments, NSString *quote, NSInteger occurrence,
                                                   RCTUIView *coordinateView)
{
  NSMutableString *text = [NSMutableString string];
  NSMutableArray<ENRMPlatformTextView *> *views = [NSMutableArray array];
  NSMutableArray<NSValue *> *ranges = [NSMutableArray array];
  for (RCTUIView *segment in segments) {
    ENRMCollectSpanText(segment, text, views, ranges);
  }
  NSMutableArray<NSArray<NSNumber *> *> *rects = [NSMutableArray array];
  NSRange span = ENRMFindQuote(text, quote, occurrence);
  if (span.location == NSNotFound)
    return rects;
  for (NSUInteger i = 0; i < views.count; i++) {
    NSRange range = ranges[i].rangeValue;
    NSRange hit = NSIntersectionRange(range, span);
    if (hit.length > 0)
      [rects addObjectsFromArray:ENRMSpanLineRects(views[i], NSMakeRange(hit.location - range.location, hit.length),
                                                   coordinateView)];
  }
  return rects;
}

NSString *ENRMSelectionInWindow(ENRMPlatformTextView *textView, RCTUIView *coordinateView, CGRect *windowRect)
{
  *windowRect = CGRectZero;
  NSRange range = textView.selectedRange;
  if (range.location == NSNotFound || range.length == 0 || NSMaxRange(range) > textView.textStorage.length)
    return @"";
  CGRect box = CGRectNull;
  for (NSArray<NSNumber *> *line in ENRMSpanLineRects(textView, range, coordinateView)) {
    box = CGRectUnion(box, CGRectMake(line[0].doubleValue, line[1].doubleValue, line[2].doubleValue, line[3].doubleValue));
  }
  if (CGRectIsNull(box))
    return @"";
  *windowRect = [coordinateView convertRect:box toView:nil];
  return ENRMStringByExpandingLinkPills([textView.textStorage attributedSubstringFromRange:range]) ?: @"";
}

NSString *ENRMSpanRectsJSON(NSArray<NSArray<NSNumber *> *> *rects)
{
  NSData *data = [NSJSONSerialization dataWithJSONObject:rects options:0 error:NULL];
  return data ? [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding] : @"[]";
}

#if !TARGET_OS_OSX
// The outermost visible edit menu view under `view`, skipping containers that span the window (the menu's
// full-screen host, which only passes touches through).
static UIView *_Nullable ENRMFindEditMenuView(UIView *view, CGSize windowSize)
{
  if (view.hidden || view.alpha < 0.01)
    return nil;
  NSString *name = NSStringFromClass(view.class);
  if ([name rangeOfString:@"EditMenu"].location != NSNotFound) {
    CGSize size = view.bounds.size;
    BOOL spansWindow = size.width >= windowSize.width * 0.9 && size.height >= windowSize.height * 0.5;
    if (!spansWindow && size.width > 0 && size.height > 0)
      return view;
  }
  // The menu is added last, so look at the newest subviews first.
  for (UIView *subview in view.subviews.reverseObjectEnumerator) {
    UIView *found = ENRMFindEditMenuView(subview, windowSize);
    if (found)
      return found;
  }
  return nil;
}

CGRect ENRMEditMenuFrameInWindow(UIView *anchor)
{
  UIWindow *window = anchor.window;
  if (!window)
    return CGRectNull;
  NSArray<UIWindow *> *windows = window.windowScene ? window.windowScene.windows : @[ window ];
  for (UIWindow *candidate in windows.reverseObjectEnumerator) {
    if (candidate.hidden)
      continue;
    UIView *menu = ENRMFindEditMenuView(candidate, candidate.bounds.size);
    if (!menu)
      continue;
    CGRect frame = [menu convertRect:menu.bounds toCoordinateSpace:window];
    // A menu is one short row; anything else is not the menu.
    if (frame.size.height > 160)
      return CGRectNull;
    return frame;
  }
  return CGRectNull;
}
#endif
