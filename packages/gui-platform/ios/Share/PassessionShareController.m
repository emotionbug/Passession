#import <UIKit/UIKit.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>
#import <ImageIO/ImageIO.h>
#import <notify.h>
#import <fcntl.h>
#import <sys/stat.h>
#import <unistd.h>

static const NSUInteger MiB = 1024 * 1024;

// Keep temporary provider URLs within the lifetime of their completion block.
// Only this batch's numbered copies and a manifest ever enter the App Group.
@interface PassessionShareController : UIViewController
@property(nonatomic, strong) UILabel *status;
@property(nonatomic, strong) UIButton *save;
@property(nonatomic, strong) NSProgress *progress;
@property(nonatomic, strong) NSArray<NSItemProvider *> *providers;
@property(nonatomic, strong) NSMutableArray<NSDictionary *> *files;
@property(nonatomic, strong) NSMutableString *text;
@property(nonatomic, strong) NSURL *staging;
@property(nonatomic, strong) NSURL *destination;
@property(nonatomic) NSUInteger bytes;
@property(atomic) BOOL cancelled;
@end

@implementation PassessionShareController

- (UIButton *)button:(NSString *)title action:(SEL)action primary:(BOOL)primary {
    UIButtonConfiguration *style = primary ? UIButtonConfiguration.filledButtonConfiguration
                                           : UIButtonConfiguration.plainButtonConfiguration;
    style.title = title;
    UIButton *button = [UIButton buttonWithConfiguration:style primaryAction:nil];
    button.titleLabel.numberOfLines = 0;
    button.titleLabel.adjustsFontForContentSizeCategory = YES;
    [button.heightAnchor constraintGreaterThanOrEqualToConstant:44].active = YES;
    [button addTarget:self action:action forControlEvents:UIControlEventTouchUpInside];
    return button;
}

- (void)viewDidLoad {
    [super viewDidLoad];
    self.view.backgroundColor = UIColor.systemBackgroundColor;
    self.preferredContentSize = CGSizeMake(440, 300);
    self.modalInPresentation = YES;
    self.status = [UILabel new];
    self.status.text = NSLocalizedString(@"offer", nil);
    self.status.numberOfLines = 0;
    self.status.font = [UIFont preferredFontForTextStyle:UIFontTextStyleBody];
    self.status.adjustsFontForContentSizeCategory = YES;
    self.save = [self button:NSLocalizedString(@"save", nil) action:@selector(begin) primary:YES];
    UIButton *cancel = [self button:NSLocalizedString(@"cancel", nil) action:@selector(cancel) primary:NO];
    UIStackView *stack = [[UIStackView alloc] initWithArrangedSubviews:@[self.status, self.save, cancel]];
    stack.axis = UILayoutConstraintAxisVertical;
    stack.spacing = 16;
    UIScrollView *scroll = [UIScrollView new];
    [self.view addSubview:scroll];
    [scroll addSubview:stack];
    scroll.translatesAutoresizingMaskIntoConstraints = NO;
    stack.translatesAutoresizingMaskIntoConstraints = NO;
    UILayoutGuide *safe = self.view.safeAreaLayoutGuide;
    UILayoutGuide *content = scroll.contentLayoutGuide;
    [NSLayoutConstraint activateConstraints:@[
        [scroll.topAnchor constraintEqualToAnchor:safe.topAnchor],
        [scroll.bottomAnchor constraintEqualToAnchor:safe.bottomAnchor],
        [scroll.leftAnchor constraintEqualToAnchor:safe.leftAnchor],
        [scroll.rightAnchor constraintEqualToAnchor:safe.rightAnchor],
        [stack.leftAnchor constraintEqualToAnchor:content.leftAnchor constant:24],
        [stack.rightAnchor constraintEqualToAnchor:content.rightAnchor constant:-24],
        [stack.topAnchor constraintEqualToAnchor:content.topAnchor constant:24],
        [stack.bottomAnchor constraintEqualToAnchor:content.bottomAnchor constant:-24],
        [stack.widthAnchor constraintEqualToAnchor:scroll.frameLayoutGuide.widthAnchor constant:-48],
    ]];
}

- (void)cancel {
    self.cancelled = YES;
    [self.progress cancel];
    if (self.staging) [NSFileManager.defaultManager removeItemAtURL:self.staging error:nil];
    [self.extensionContext cancelRequestWithError:[NSError errorWithDomain:NSCocoaErrorDomain
        code:NSUserCancelledError userInfo:nil]];
}

- (void)fail:(NSString *)key {
    if (self.staging) [NSFileManager.defaultManager removeItemAtURL:self.staging error:nil];
    self.status.text = NSLocalizedString(key, nil);
    self.save.hidden = YES;
    UIAccessibilityPostNotification(UIAccessibilityAnnouncementNotification, self.status.text);
}

- (NSString *)addText:(NSString *)value {
    if (value.length == 0) return @"unreadable";
    if (value.length > 65536) return @"limits";
    if (self.text.length) [self.text appendString:@"\n"];
    [self.text appendString:value];
    return [self.text lengthOfBytesUsingEncoding:NSUTF8StringEncoding] > 65536 ? @"limits" : nil;
}

- (void)begin {
    self.save.enabled = NO;
    self.status.text = NSLocalizedString(@"saving", nil);
    self.files = [NSMutableArray array];
    self.text = [NSMutableString string];
    NSMutableArray *providers = [NSMutableArray array];
    for (NSExtensionItem *item in self.extensionContext.inputItems) {
        if (item.attachments.count) {
            [providers addObjectsFromArray:item.attachments];
        } else if (item.attributedContentText.length) {
            NSString *failure = [self addText:item.attributedContentText.string];
            if (failure) { [self fail:failure]; return; }
        }
    }
    if (providers.count > 8) { [self fail:@"limits"]; return; }
    self.providers = providers;
    NSFileManager *manager = NSFileManager.defaultManager;
    NSURL *group = [manager containerURLForSecurityApplicationGroupIdentifier:@"group.sh.paseo.sessions"];
    NSURL *root = [group URLByAppendingPathComponent:@"Library/Caches/psess-inbound-share" isDirectory:YES];
    if (!root || ![manager createDirectoryAtURL:root withIntermediateDirectories:YES attributes:nil error:nil]) {
        [self fail:@"unreadable"];
        return;
    }
    // A killed extension may not run its cancel handler. Leave active copies alone.
    for (NSURL *url in [manager contentsOfDirectoryAtURL:root includingPropertiesForKeys:@[NSURLCreationDateKey]
                                                 options:0 error:nil]) {
        NSDate *date = nil;
        if ([url.lastPathComponent hasPrefix:@"staging-"] && [url getResourceValue:&date forKey:NSURLCreationDateKey error:nil]
                && date.timeIntervalSinceNow < -3600) {
            [manager removeItemAtURL:url error:nil];
        }
    }
    self.destination = [root URLByAppendingPathComponent:@"batch-share" isDirectory:YES];
    if ([manager fileExistsAtPath:self.destination.path]) { [self fail:@"busy"]; return; }
    NSString *name = [@"staging-" stringByAppendingString:NSUUID.UUID.UUIDString];
    self.staging = [root URLByAppendingPathComponent:name isDirectory:YES];
    if (![manager createDirectoryAtURL:self.staging withIntermediateDirectories:NO
                            attributes:@{NSFileProtectionKey:NSFileProtectionComplete} error:nil]) {
        [self fail:@"unreadable"];
        return;
    }
    [self load:0];
}

- (void)publish {
    if (!self.files.count && !self.text.length) { [self fail:@"unreadable"]; return; }
    NSData *data = [NSJSONSerialization dataWithJSONObject:@{@"text":self.text, @"files":self.files}
                                                    options:0 error:nil];
    NSURL *manifest = [self.staging URLByAppendingPathComponent:@"manifest.json"];
    if (![data writeToURL:manifest options:NSDataWritingFileProtectionComplete error:nil]) {
        [self fail:@"unreadable"];
        return;
    }
    NSFileManager *manager = NSFileManager.defaultManager;
    if (![manager moveItemAtURL:self.staging toURL:self.destination error:nil]) {
        [self fail:[manager fileExistsAtPath:self.destination.path] ? @"busy" : @"unreadable"];
        return;
    }
    self.staging = nil;
    notify_post("sh.paseo.sessions.share.ready");
    [self.extensionContext completeRequestReturningItems:nil completionHandler:nil];
}

// Stream on the provider's background completion queue, never decoding a bitmap.
- (NSString *)copyFile:(NSURL *)source type:(UTType *)type suggested:(NSString *)suggested {
    if (!source.isFileURL || self.cancelled) return @"unreadable";
    NSString *slot = [NSString stringWithFormat:@"item-%lu", (unsigned long)self.files.count + 1];
    NSURL *destination = [self.staging URLByAppendingPathComponent:slot];
    int input = open(source.fileSystemRepresentation, O_RDONLY | O_NOFOLLOW | O_NONBLOCK);
    if (input < 0) return @"unreadable";
    struct stat info;
    if (fstat(input, &info) || !S_ISREG(info.st_mode) || info.st_size <= 0) {
        close(input);
        return @"unreadable";
    }
    NSUInteger limit = MIN(12 * MiB, 24 * MiB - self.bytes);
    if ((uint64_t)info.st_size > limit) { close(input); return @"limits"; }
    int output = open(destination.fileSystemRepresentation, O_CREAT | O_WRONLY | O_EXCL, 0600);
    if (output < 0) { close(input); return @"unreadable"; }
    uint8_t buffer[32768];
    NSUInteger copied = 0;
    while (!self.cancelled && copied < (NSUInteger)info.st_size) {
        ssize_t count = read(input, buffer, MIN(sizeof(buffer), (NSUInteger)info.st_size - copied));
        if (count <= 0 || write(output, buffer, count) != count) break;
        copied += count;
    }
    close(input);
    if (close(output) || copied != (NSUInteger)info.st_size || self.cancelled) return @"unreadable";
    if ([type conformsToType:UTTypeImage]) {
        CGImageSourceRef image = CGImageSourceCreateWithURL((__bridge CFURLRef)destination, NULL);
        if (!image) return @"unreadable";
        NSDictionary *properties = CFBridgingRelease(CGImageSourceCopyPropertiesAtIndex(image, 0, NULL));
        NSString *detected = (__bridge NSString *)CGImageSourceGetType(image);
        type = detected ? [UTType typeWithIdentifier:detected] : nil;
        CFRelease(image);
        NSUInteger width = [properties[(__bridge NSString *)kCGImagePropertyPixelWidth] unsignedIntegerValue];
        NSUInteger height = [properties[(__bridge NSString *)kCGImagePropertyPixelHeight] unsignedIntegerValue];
        if (!width || !height || ![type conformsToType:UTTypeImage]) return @"unreadable";
        if (width > 8192 || height > 8192 || width * height > 32000000) return @"limits";
    }
    NSString *name = suggested.length ? suggested.lastPathComponent : source.lastPathComponent;
    if (!name.length) name = slot;
    if (!name.pathExtension.length && type.preferredFilenameExtension.length) {
        name = [name stringByAppendingPathExtension:type.preferredFilenameExtension];
    }
    if (name.length > 255) name = slot;
    [self.files addObject:@{@"name":name, @"size":@(copied), @"mimeType":type.preferredMIMEType ?: @"application/octet-stream"}];
    self.bytes += copied;
    return nil;
}

- (void)load:(NSUInteger)index {
    if (self.cancelled) return;
    if (index == self.providers.count) { [self publish]; return; }
    NSItemProvider *provider = self.providers[index];
    void (^next)(NSString *) = ^(NSString *error) {
        dispatch_async(dispatch_get_main_queue(), ^{
            self.progress = nil;
            if (self.cancelled) return;
            if (error) [self fail:error];
            else [self load:index + 1];
        });
    };
    BOOL file = [provider hasItemConformingToTypeIdentifier:UTTypeFileURL.identifier];
    BOOL link = !file && [provider hasItemConformingToTypeIdentifier:UTTypeURL.identifier];
    BOOL plain = !file && !provider.suggestedName.pathExtension.length
        && [provider hasItemConformingToTypeIdentifier:UTTypePlainText.identifier];
    if (link || plain) {
        UTType *type = link ? UTTypeURL : UTTypePlainText;
        [provider loadItemForTypeIdentifier:type.identifier options:nil
            completionHandler:^(id<NSSecureCoding> value, NSError *error) {
                if (self.cancelled) return;
                id item = value;
                if ([item isKindOfClass:NSURL.class] && ![item isFileURL]) item = [item absoluteString];
                if ([item isKindOfClass:NSData.class] && [item length] <= 65536) {
                    item = [[NSString alloc] initWithData:item encoding:NSUTF8StringEncoding];
                }
                next([item isKindOfClass:NSString.class] ? [self addText:item] : @"unreadable");
            }];
        return;
    }
    for (NSString *identifier in provider.registeredTypeIdentifiers) {
        UTType *type = [UTType typeWithIdentifier:identifier];
        if (![type conformsToType:UTTypeData] || [type conformsToType:UTTypeURL]) continue;
        self.progress = [provider loadFileRepresentationForTypeIdentifier:identifier
            completionHandler:^(NSURL *url, NSError *error) {
                next([self copyFile:url type:type suggested:provider.suggestedName]);
            }];
        return;
    }
    if (file) {
        [provider loadItemForTypeIdentifier:UTTypeFileURL.identifier options:nil
            completionHandler:^(id<NSSecureCoding> value, NSError *error) {
                if (self.cancelled) return;
                NSURL *url = (NSURL *)value;
                if (![url isKindOfClass:NSURL.class] || !url.isFileURL) { next(@"unreadable"); return; }
                BOOL scoped = [url startAccessingSecurityScopedResource];
                UTType *type = [UTType typeWithFilenameExtension:url.pathExtension] ?: UTTypeData;
                NSString *failure = [self copyFile:url type:type suggested:provider.suggestedName];
                if (scoped) [url stopAccessingSecurityScopedResource];
                next(failure);
            }];
        return;
    }
    [self fail:@"unreadable"];
}
@end
