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
  NSRegularExpression *regex = [NSRegularExpression regularExpressionWithPattern:pattern
                                                                        options:NSRegularExpressionCaseInsensitive
                                                                          error:NULL];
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
