#import "ENRMSpanRects.h"

NSArray<NSValue *> *ENRMSpanLineRects(ENRMPlatformTextView *textView, NSRange range)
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
  NSMutableArray<NSValue *> *rects = [NSMutableArray array];
  [layout enumerateLineFragmentsForGlyphRange:glyphs
                                   usingBlock:^(CGRect lineRect, CGRect usedRect, NSTextContainer *lineContainer,
                                                NSRange lineGlyphs, BOOL *stop) {
                                     NSRange part = NSIntersectionRange(lineGlyphs, glyphs);
                                     if (part.length == 0)
                                       return;
                                     CGRect span = [layout boundingRectForGlyphRange:part inTextContainer:container];
                                     CGRect box = CGRectMake(span.origin.x + inset.left, usedRect.origin.y + inset.top,
                                                             span.size.width, usedRect.size.height);
                                     [rects addObject:[NSValue valueWithCGRect:[textView convertRect:box toView:nil]]];
                                   }];
  return rects;
}

NSString *ENRMSpanRectsJSON(NSArray<NSValue *> *rects)
{
  NSMutableArray<NSArray<NSNumber *> *> *lines = [NSMutableArray arrayWithCapacity:rects.count];
  for (NSValue *value in rects) {
    CGRect rect = value.CGRectValue;
    [lines addObject:@[ @(rect.origin.x), @(rect.origin.y), @(rect.size.width), @(rect.size.height) ]];
  }
  NSData *data = [NSJSONSerialization dataWithJSONObject:lines options:0 error:nil];
  return data ? [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding] : @"[]";
}
