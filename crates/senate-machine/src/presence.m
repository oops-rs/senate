#import <Foundation/Foundation.h>
#import <LocalAuthentication/LocalAuthentication.h>

bool senate_device_owner_authenticated(const char *reason) {
    @autoreleasepool {
        NSString *text = [NSString stringWithUTF8String:reason];
        if (!text.length) return false;
        LAContext *context = [[LAContext alloc] init];
        context.touchIDAuthenticationAllowableReuseDuration = 0;
        if (![context canEvaluatePolicy:LAPolicyDeviceOwnerAuthentication error:nil]) return false;
        dispatch_semaphore_t finished = dispatch_semaphore_create(0);
        __block BOOL accepted = NO;
        [context evaluatePolicy:LAPolicyDeviceOwnerAuthentication localizedReason:text reply:^(BOOL success, NSError *error) {
            (void)error;
            accepted = success;
            dispatch_semaphore_signal(finished);
        }];
        dispatch_semaphore_wait(finished, DISPATCH_TIME_FOREVER);
        return accepted;
    }
}

// LocalAuthentication can elide a long localizedReason. Keep the complete
// grant table in a separate, read-only view in this same signed helper.
#import <AppKit/AppKit.h>
bool senate_review_personal_grants(const char *table) {
    @autoreleasepool {
        NSString *terms = [NSString stringWithUTF8String:table];
        if (!terms.length || !NSThread.isMainThread) return false;
        BOOL zh = [terms hasPrefix:@"确认"];
        [NSApplication sharedApplication];
        NSScreen *screen = NSScreen.mainScreen;
        if (!screen || screen.visibleFrame.size.width < 720 ||
            screen.visibleFrame.size.height < 560) return false;
        NSAlert *alert = [NSAlert new];
        alert.messageText = zh ? @"确认个人派单授权" : @"Confirm personal dispatch grants";
        [alert addButtonWithTitle:zh ? @"取消" : @"Cancel"];
        [alert addButtonWithTitle:zh ? @"签发所列授权" : @"Issue listed grants"];
        NSScrollView *scroll = [[NSScrollView alloc] initWithFrame:NSMakeRect(0, 0, 540, 320)];
        scroll.hasVerticalScroller = YES;
        NSTextView *text = [[NSTextView alloc] initWithFrame:NSMakeRect(0, 0, scroll.contentSize.width, 320)];
        text.editable = NO;
        text.verticallyResizable = YES;
        text.horizontallyResizable = NO;
        text.autoresizingMask = NSViewWidthSizable;
        text.textContainer.widthTracksTextView = YES;
        text.font = [NSFont monospacedSystemFontOfSize:13 weight:NSFontWeightRegular];
        text.string = terms;
        scroll.documentView = text;
        alert.accessoryView = scroll;
        [alert layout];
        if (!NSContainsRect(NSMakeRect(0,0,screen.visibleFrame.size.width,screen.visibleFrame.size.height),
                            NSMakeRect(0,0,alert.window.frame.size.width,alert.window.frame.size.height))) return false;
        return [alert runModal] == NSAlertSecondButtonReturn;
    }
}
