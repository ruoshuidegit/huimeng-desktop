// 在本机只做几何复核，不提取人脸特征向量、不建库。返回左上原点的归一化矩形。
#import <Foundation/Foundation.h>
#import <Vision/Vision.h>
#import <CoreGraphics/CoreGraphics.h>
#include <stdint.h>

typedef struct { float x, y, w, h, confidence; int32_t text; } HMObservation;

int32_t hm_intro_observations(const uint8_t *pixels, int32_t width, int32_t height,
                              HMObservation *out, int32_t cap, int32_t detectText) {
    @autoreleasepool {
        @try {
            CGColorSpaceRef color = CGColorSpaceCreateDeviceRGB();
            CGDataProviderRef data = CGDataProviderCreateWithData(NULL, pixels, (size_t)width * height * 4, NULL);
            if (!color || !data) {
                if (color) CGColorSpaceRelease(color);
                if (data) CGDataProviderRelease(data);
                return -1;
            }
            CGImageRef image = CGImageCreate(width, height, 8, 32, width * 4, color,
                kCGBitmapByteOrder32Little | kCGImageAlphaNoneSkipFirst, data,
                NULL, false, kCGRenderingIntentDefault);
            CGDataProviderRelease(data);
            CGColorSpaceRelease(color);
            if (!image) return -1;
            VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithCGImage:image options:@{}];
            CGImageRelease(image);
            VNDetectFaceRectanglesRequest *faces = [VNDetectFaceRectanglesRequest new];
            VNDetectTextRectanglesRequest *words = [VNDetectTextRectanglesRequest new];
            NSArray *requests = detectText ? @[faces, words] : @[faces];
            NSError *error = nil;
            if (![handler performRequests:requests error:&error]) return -1;
            int32_t count = 0;
            for (VNRequest *request in requests) {
                for (VNDetectedObjectObservation *r in request.results) {
                    if (count >= cap) return -1;
                    CGRect b = r.boundingBox;
                    out[count++] = (HMObservation){CGRectGetMinX(b), 1.0 - CGRectGetMaxY(b),
                        CGRectGetWidth(b), CGRectGetHeight(b), r.confidence, request == words};
                }
            }
            return count;
        } @catch (NSException *exception) {
            return -1;
        }
    }
}
