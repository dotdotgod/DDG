#pragma once

#import <CoreServices/CoreServices.h>
#include <copyfile.h>
#include <fcntl.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

// Included in the shim's anonymous namespace.
struct Fd {
    int fd;
    explicit Fd(int value) : fd(value) {}
    ~Fd() { if (fd >= 0) ::close(fd); }
    Fd(const Fd&) = delete;
    explicit operator bool() const { return fd >= 0; }
};

bool private_directory(NSString* path) {
    if (!path || !path.isAbsolutePath) return false;
    if (mkdir(path.fileSystemRepresentation, 0700) != 0 && errno != EEXIST) return false;
    Fd dir(open(path.fileSystemRepresentation, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC));
    struct stat st{};
    return dir && fstat(dir.fd, &st) == 0 && st.st_uid == geteuid() &&
           ((st.st_mode & 07777) == 0700 || fchmod(dir.fd, 0700) == 0);
}

NSString* canonical_directory(NSString* folder) {
    if (!folder || !folder.isAbsolutePath) return nil;
    char path[PATH_MAX];
    struct stat st{};
    if (!realpath(folder.fileSystemRepresentation, path) || stat(path, &st) || !S_ISDIR(st.st_mode)) return nil;
    return [NSFileManager.defaultManager stringWithFileSystemRepresentation:path length:strlen(path)];
}

bool valid_filename(NSString* name) {
    if (!name.length || [name isEqualToString:@"."] || [name isEqualToString:@".."]) return false;
    return [name rangeOfCharacterFromSet:NSCharacterSet.controlCharacterSet].location == NSNotFound &&
           [name rangeOfCharacterFromSet:[NSCharacterSet characterSetWithCharactersInString:@"/\\:"]].location == NSNotFound;
}

NSString* publish_download(NSString* stage, NSURL* source, NSString* folder, NSString* name, bool auto_name) {
    Fd from(open(stage.fileSystemRepresentation, O_RDONLY | O_NOFOLLOW | O_CLOEXEC));
    Fd dir(open(folder.fileSystemRepresentation, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC));
    struct stat st{};
    char actual[PATH_MAX];
    if (!from || fstat(from.fd, &st) != 0 || !S_ISREG(st.st_mode) || !dir ||
        fcntl(dir.fd, F_GETPATH, actual) < 0 || strcmp(actual, folder.fileSystemRepresentation) != 0) return nil;

    // Carry Chromium's quarantine, or apply macOS web-download quarantine before publication.
    NSURL* staged = [NSURL fileURLWithPath:stage];
    id quarantine = nil;
    if (![staged getResourceValue:&quarantine forKey:NSURLQuarantinePropertiesKey error:nil] || !quarantine) {
        NSDictionary* props = @{
            (__bridge NSString*)kLSQuarantineTypeKey: (__bridge NSString*)kLSQuarantineTypeWebDownload,
            (__bridge NSString*)kLSQuarantineAgentNameKey: @"DDG",
            (__bridge NSString*)kLSQuarantineDataURLKey: source,
        };
        if (![staged setResourceValue:props forKey:NSURLQuarantinePropertiesKey error:nil]) return nil;
    }

    NSString* temporary = [@".ddg-download-" stringByAppendingString:NSUUID.UUID.UUIDString];
    const char* tmp = temporary.fileSystemRepresentation;
    Fd to(openat(dir.fd, tmp, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600));
    if (!to) return nil;
    if (fcopyfile(from.fd, to.fd, nullptr, COPYFILE_DATA | COPYFILE_XATTR) == 0 && fsync(to.fd) == 0) {
        NSString* candidate = name;
        for (unsigned i = 1;; ++i) {
            if (renameatx_np(dir.fd, tmp, dir.fd, candidate.fileSystemRepresentation, RENAME_EXCL) == 0) {
                return [folder stringByAppendingPathComponent:candidate];
            }
            // Bound retries if the folder is full of collisions or another writer races every name.
            if (errno != EEXIST || !auto_name || i == 100) break;
            NSString* stem = [NSString stringWithFormat:@"%@ (%u)", name.stringByDeletingPathExtension, i];
            candidate = name.pathExtension.length ? [stem stringByAppendingPathExtension:name.pathExtension] : stem;
        }
    }
    unlinkat(dir.fd, tmp, 0);
    return nil;
}

bool record_download(NSString* history, NSString* key, NSString* path) {
    if (!key) return true;
    NSString* lock_path = [history stringByAppendingPathComponent:[key stringByAppendingString:@".lock"]];
    Fd lock(open(lock_path.fileSystemRepresentation, O_CREAT | O_NOFOLLOW | O_CLOEXEC | O_RDWR | O_NONBLOCK, 0600));
    struct stat st{};
    if (!lock || fstat(lock.fd, &st) != 0 || !S_ISREG(st.st_mode) || st.st_uid != geteuid() ||
        flock(lock.fd, LOCK_EX | LOCK_NB)) return false;
    NSString* json_path = [history stringByAppendingPathComponent:[key stringByAppendingString:@".json"]];
    NSMutableArray* entries = [NSMutableArray arrayWithObject:path];
    Fd file(open(json_path.fileSystemRepresentation, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK));
    if (file) {
        constexpr size_t limit = 1024 * 1024;
        if (fstat(file.fd, &st) != 0 || !S_ISREG(st.st_mode) || st.st_size < 0 || uint64_t(st.st_size) > limit) return false;
        NSFileHandle* reader = [[NSFileHandle alloc] initWithFileDescriptor:file.fd closeOnDealloc:NO];
        NSData* data = [reader readDataUpToLength:limit + 1 error:nil];
        if (!data || data.length > limit) return false;
        id old = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
        if (![old isKindOfClass:NSArray.class] || [old count] > 100) return false;
        for (id entry in old) {
            if (entries.count == 100) break;
            if (![entry isKindOfClass:NSString.class] || ![entry isAbsolutePath]) return false;
            [entries addObject:entry];
        }
    } else if (errno != ENOENT) {
        return false;
    }
    NSData* data = [NSJSONSerialization dataWithJSONObject:entries options:0 error:nil];
    return [data writeToFile:json_path options:NSDataWritingAtomic error:nil];
}
