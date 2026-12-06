#import <AppKit/AppKit.h>
#import <CoreFoundation/CoreFoundation.h>
#import <UserNotifications/UserNotifications.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

bool ddg_recovery_window_unlocked(void) {
    NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
    if (![NSApp isActive] || ![session[@"kCGSSessionOnConsoleKey"] isEqual:@YES]) return false;
    NSNumber *locked = session[@"CGSSessionScreenIsLocked"];
    return !locked || [locked isEqual:@NO];
}

static UNUserNotificationCenter *center;
static void (*onClick)(const uint8_t *, size_t);
static void (*onPermission)(uint8_t);

static BOOL boundedString(id value, NSUInteger limit) {
    if (![value isKindOfClass:NSString.class]) return NO;
    NSUInteger length = [value lengthOfBytesUsingEncoding:NSUTF8StringEncoding];
    return length > 0 && length <= limit;
}

static BOOL unsignedInteger(id value) {
    if (![value isKindOfClass:NSNumber.class] ||
        CFGetTypeID((__bridge CFTypeRef)value) == CFBooleanGetTypeID()) return NO;
    const char *type = [value objCType];
    return type && type[0] && !type[1] && strchr("cCsSiIlLqQ", type[0]) &&
           ![[value stringValue] hasPrefix:@"-"];
}

@interface DdgNotificationDelegate : NSObject <UNUserNotificationCenterDelegate>
@end

@implementation DdgNotificationDelegate
- (void)userNotificationCenter:(UNUserNotificationCenter *)notificationCenter
       willPresentNotification:(UNNotification *)notification
         withCompletionHandler:(void (^)(UNNotificationPresentationOptions))complete {
    dispatch_async(dispatch_get_main_queue(), ^{
        UNNotificationPresentationOptions options = 0;
        @try {
            if (!(NSApp.isActive && NSApp.keyWindow)) {
                options = UNNotificationPresentationOptionList | UNNotificationPresentationOptionBanner;
                if (notification.request.content.sound) options |= UNNotificationPresentationOptionSound;
            }
        } @catch (NSException *exception) {
            options = 0;
        } @finally {
            complete(options);
        }
    });
}

- (void)userNotificationCenter:(UNUserNotificationCenter *)notificationCenter
 didReceiveNotificationResponse:(UNNotificationResponse *)response
         withCompletionHandler:(void (^)(void))complete {
    @try {
        if (![response.actionIdentifier isEqualToString:UNNotificationDefaultActionIdentifier] || !onClick) return;
        NSDictionary *info = response.notification.request.content.userInfo;
        id v = info[@"v"], generation = info[@"run_generation"];
        id host = info[@"host_id"], identity = info[@"host_identity"], tab = info[@"tab_id"];
        if (!unsignedInteger(v) || [v unsignedLongLongValue] != 1 ||
            !unsignedInteger(generation) || [generation unsignedLongLongValue] == 0 ||
            !boundedString(host, 128) || !boundedString(identity, 128) || !boundedString(tab, 30)) return;
        // Project the known fields before serializing; ignore any other objects in userInfo.
        NSData *bytes = [NSJSONSerialization dataWithJSONObject:@{
            @"v": @1, @"host_id": host, @"host_identity": identity, @"tab_id": tab,
            @"run_generation": @([generation unsignedLongLongValue]),
        } options:0 error:NULL];
        if (bytes.length) onClick(bytes.bytes, bytes.length);
    } @catch (NSException *exception) {
        // OS response is not trusted. Bad responses do not affect the UI.
    } @finally {
        complete();
    }
}
@end

static DdgNotificationDelegate *delegate;

uint8_t ddg_notify_init(void (*click)(const uint8_t *, size_t), void (*permission)(uint8_t)) {
    @try {
        NSBundle *bundle = NSBundle.mainBundle;
        if (![bundle.bundlePath hasSuffix:@".app"] || !bundle.bundleIdentifier.length ||
            ![bundle.executablePath.lastPathComponent isEqualToString:@"ddg-native"]) return 0;
        center = UNUserNotificationCenter.currentNotificationCenter;
        if (!center) return 2;
        onClick = click;
        onPermission = permission;
        if (!delegate) delegate = [DdgNotificationDelegate new];
        center.delegate = delegate;
        return 1;
    } @catch (NSException *exception) {
        return 2;
    }
}

void ddg_notify_refresh_permission(void) {
    @try {
        [center getNotificationSettingsWithCompletionHandler:^(UNNotificationSettings *settings) {
            switch (settings.authorizationStatus) {
                case UNAuthorizationStatusNotDetermined: onPermission(0); break;
                case UNAuthorizationStatusDenied: onPermission(1); break;
                case UNAuthorizationStatusAuthorized:
                case UNAuthorizationStatusProvisional: onPermission(2); break;
                default: onPermission(3); break;
            }
        }];
    } @catch (NSException *exception) {
        onPermission(3);
    }
}

void ddg_notify_request_permission(void) {
    @try {
        [center requestAuthorizationWithOptions:UNAuthorizationOptionAlert | UNAuthorizationOptionSound
                             completionHandler:^(BOOL granted, NSError *error) {
            (void)granted;
            if (error) onPermission(3);
            else ddg_notify_refresh_permission();
        }];
    } @catch (NSException *exception) {
        onPermission(3);
    }
}

void ddg_notify_post(const char *identifier, const char *title, const char *body,
                     const char *host, const char *identity, const char *tab, uint64_t generation, bool sound) {
    @try {
        UNMutableNotificationContent *content = [UNMutableNotificationContent new];
        content.title = @(title);
        content.body = @(body);
        if (sound) content.sound = UNNotificationSound.defaultSound;
        content.userInfo = @{
            @"v": @1, @"host_id": @(host), @"host_identity": @(identity), @"tab_id": @(tab),
            @"run_generation": @(generation),
        };
        [center addNotificationRequest:[UNNotificationRequest requestWithIdentifier:@(identifier)
                                      content:content trigger:nil] withCompletionHandler:nil];
    } @catch (NSException *exception) {
        // Delivery may be denied by the OS. Do not substitute another channel.
    }
}

void ddg_notify_beep(void) {
    dispatch_async(dispatch_get_main_queue(), ^{ NSBeep(); });
}

void ddg_notify_open_settings(void) {
    [NSWorkspace.sharedWorkspace openURL:[NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.notifications"]];
}
