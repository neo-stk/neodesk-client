#include <DiskArbitration/DiskArbitration.h>
#include <IOKit/IOKitLib.h>
#include <dispatch/dispatch.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mount.h>
#include <sys/types.h>
#include <unistd.h>

#include <fstream>
#include <map>
#include <set>
#include <string>
#include <vector>

namespace {
constexpr unsigned Usb = 1;
constexpr unsigned Optical = 2;
// The disk rule's volume parts (neo-stk/neodesk#831): mounted read-only,
// mounted hidden from Finder (nobrowse)
constexpr unsigned ReadOnly = 4;
constexpr unsigned Hidden = 8;

struct Rules {
    bool usb = false;
    bool optical = false;
    std::set<uint32_t> allowed;
};

struct Volumes {
    bool readonly = false;
    // Disk images count as removable disks: for the harness only, which has
    // no USB drive (resource_control/macos/volumes.rs)
    bool images = false;
    // Mount points to hide, /Volumes/<name>
    std::set<std::string> hide;
    // False until the hidden partitions were set since the start: until
    // then hidden volumes stay as they are
    bool hide_known = false;
};

dispatch_queue_t queue;
DASessionRef session;
Rules rules;
Volumes volumes;
// The whole disk the system runs from, never made read-only
std::string system_whole;
// Our own mounts with the rule's options while they run: approved once
std::set<std::string> ours;
// Volumes mounted with the rule's options, mounted plainly again when the
// rule goes; kept in /var/run, as the mounts end with a restart too
std::set<std::string> remounted;
const char *const RemountedFile = "/var/run/neodesk-remounted-volumes";
// These objects are retained while Disk Arbitration considers them present.
std::map<std::string, DADiskRef> disks;
std::set<std::string> pending;
std::set<std::string> failed;

void save_remounted() {
    if (remounted.empty()) {
        unlink(RemountedFile);
        return;
    }
    std::ofstream out(RemountedFile, std::ios::trunc);
    for (const auto &name : remounted) {
        out << name << "\n";
    }
}

void load_remounted() {
    std::ifstream in(RemountedFile);
    std::string name;
    while (std::getline(in, name)) {
        if (!name.empty()) {
            remounted.insert(name);
        }
    }
}

std::string text(CFTypeRef value) {
    if (!value || CFGetTypeID(value) != CFStringGetTypeID()) {
        return {};
    }
    char buffer[1024];
    if (!CFStringGetCString(static_cast<CFStringRef>(value), buffer, sizeof buffer, kCFStringEncodingUTF8)) {
        return {};
    }
    return buffer;
}

std::string url_path(CFTypeRef value) {
    if (!value || CFGetTypeID(value) != CFURLGetTypeID()) {
        return {};
    }
    char buffer[1024];
    if (!CFURLGetFileSystemRepresentation(static_cast<CFURLRef>(value), true,
            reinterpret_cast<UInt8 *>(buffer), sizeof buffer)) {
        return {};
    }
    return buffer;
}

bool flag(CFDictionaryRef description, CFStringRef key, bool fallback) {
    auto value = CFDictionaryGetValue(description, key);
    if (!value || CFGetTypeID(value) != CFBooleanGetTypeID()) {
        return fallback;
    }
    return CFBooleanGetValue(static_cast<CFBooleanRef>(value));
}

std::string whole_name(DADiskRef disk) {
    std::string name;
    if (auto whole = DADiskCopyWholeDisk(disk)) {
        if (const char *bsd = DADiskGetBSDName(whole)) {
            name = bsd;
        }
        CFRelease(whole);
    }
    return name;
}

// What the volume rules want for a disk: ReadOnly for a volume on a
// removable or external disk (USB, SD card, removable or ejectable media,
// not internal) while the rule is on, Hidden for one whose mount point is
// on the list. Disk images count only for the harness; the disk the system
// runs from never does.
unsigned wanted(DADiskRef disk, std::string *point = nullptr) {
    auto description = DADiskCopyDescription(disk);
    if (!description) {
        return 0;
    }
    unsigned want = 0;
    // Only volumes: a disk with a file system Disk Arbitration knows
    if (CFDictionaryGetValue(description, kDADiskDescriptionVolumeKindKey)) {
        auto path = url_path(CFDictionaryGetValue(description, kDADiskDescriptionVolumePathKey));
        if (path.empty()) {
            auto name = text(CFDictionaryGetValue(description, kDADiskDescriptionVolumeNameKey));
            if (!name.empty()) {
                path = "/Volumes/" + name;
            }
        }
        if (point) {
            *point = path;
        }
        const auto protocol = text(CFDictionaryGetValue(description, kDADiskDescriptionDeviceProtocolKey));
        const auto model = text(CFDictionaryGetValue(description, kDADiskDescriptionDeviceModelKey));
        const bool image = protocol == "Disk Image" || model == "Disk Image";
        const bool external = !flag(description, kDADiskDescriptionDeviceInternalKey, true)
            || flag(description, kDADiskDescriptionMediaRemovableKey, false)
            || flag(description, kDADiskDescriptionMediaEjectableKey, false)
            || protocol == "USB" || protocol == "Secure Digital";
        const bool system = !system_whole.empty() && whole_name(disk) == system_whole;
        if (volumes.readonly && external && !system && (!image || volumes.images)) {
            want |= ReadOnly;
        }
        if (!path.empty() && volumes.hide.count(path)) {
            want |= Hidden;
        }
    }
    CFRelease(description);
    return want;
}

// The rule's options a mounted volume has now.
unsigned mounted_with(const std::string &point) {
    struct statfs info;
    if (point.empty() || statfs(point.c_str(), &info) != 0) {
        return 0;
    }
    return ((info.f_flags & MNT_RDONLY) ? ReadOnly : 0) | ((info.f_flags & MNT_DONTBROWSE) ? Hidden : 0);
}

// One line on the service's stderr per mount or unmount NeoDesk asked for
void note(const char *what, const char *name, unsigned options, DADissenterRef error) {
    if (error) {
        fprintf(stderr, "resource control: %s %s (options %u) failed: 0x%x %s\n", what, name ? name : "?", options,
            DADissenterGetStatus(error), text(DADissenterGetStatusString(error)).c_str());
    } else {
        fprintf(stderr, "resource control: %s %s (options %u)\n", what, name ? name : "?", options);
    }
    fflush(stderr);
}

void mounted(DADiskRef disk, DADissenterRef error, void *context) {
    const char *name = DADiskGetBSDName(disk);
    const unsigned options = static_cast<unsigned>(reinterpret_cast<uintptr_t>(context));
    note("mounted", name, options, error);
    if (!name) {
        return;
    }
    ours.erase(name);
    pending.erase(name);
    if (error) {
        failed.insert(name);
    } else if (options) {
        remounted.insert(name);
    } else {
        remounted.erase(name);
    }
    save_remounted();
}

// Mounts the volume with the rule's options; our own mount request passes
// the approval callback once.
void mount_with(DADiskRef disk, const std::string &name, unsigned options) {
    std::vector<CFStringRef> arguments;
    if (options & ReadOnly) {
        arguments.push_back(CFSTR("rdonly"));
    }
    if (options & Hidden) {
        arguments.push_back(CFSTR("nobrowse"));
    }
    arguments.push_back(nullptr);
    ours.insert(name);
    pending.insert(name);
    DADiskMountWithArguments(disk, nullptr, kDADiskMountOptionDefault, mounted,
        reinterpret_cast<void *>(static_cast<uintptr_t>(options)), arguments.data());
}

bool number(io_registry_entry_t object, CFStringRef name, uint32_t &out) {
    auto property = IORegistryEntryCreateCFProperty(object, name, kCFAllocatorDefault, 0);
    if (!property) {
        return false;
    }
    int32_t value = 0;
    bool ok = CFGetTypeID(property) == CFNumberGetTypeID()
        && CFNumberGetValue(static_cast<CFNumberRef>(property), kCFNumberSInt32Type, &value)
        && value >= 0 && value <= UINT16_MAX;
    CFRelease(property);
    if (ok) {
        out = static_cast<uint32_t>(value);
    }
    return ok;
}

unsigned restriction(DADiskRef disk) {
    bool optical = false;
    bool usb = false;
    bool identified = false;
    uint32_t vendor = 0, product = 0;
    // Device protocol also covers a USB disk whose vendor ID is unavailable.
    auto description = DADiskCopyDescription(disk);
    if (description) {
        auto protocol = CFDictionaryGetValue(description, kDADiskDescriptionDeviceProtocolKey);
        usb = protocol && CFEqual(protocol, CFSTR("USB"));
        CFRelease(description);
    }
    for (auto media = DADiskCopyIOMedia(disk); media;) {
        optical = optical || IOObjectConformsTo(media, "IOCDMedia")
            || IOObjectConformsTo(media, "IODVDMedia") || IOObjectConformsTo(media, "IOBDMedia");
        if (IOObjectConformsTo(media, "IOUSBHostDevice") || IOObjectConformsTo(media, "IOUSBDevice")) {
            usb = true;
            identified = number(media, CFSTR("idVendor"), vendor)
                && number(media, CFSTR("idProduct"), product);
            IOObjectRelease(media);
            break;
        }
        io_registry_entry_t parent = IO_OBJECT_NULL;
        IORegistryEntryGetParentEntry(media, kIOServicePlane, &parent);
        IOObjectRelease(media);
        media = parent;
    }
    unsigned blocked = optical && rules.optical ? Optical : 0;
    if (usb && rules.usb && !(identified && rules.allowed.count((vendor << 16) | product))) {
        blocked |= Usb;
    }
    return blocked;
}

DADissenterRef approve_mount(DADiskRef disk, void *) {
    if (restriction(disk)) {
        return DADissenterCreate(kCFAllocatorDefault, kDAReturnNotPermitted, CFSTR("NeoDesk resource policy"));
    }
    const char *bsd = DADiskGetBSDName(disk);
    if (!bsd) {
        return nullptr;
    }
    const std::string name = bsd;
    if (ours.count(name)) {
        return nullptr;
    }
    const unsigned options = wanted(disk);
    if (!options) {
        return nullptr;
    }
    // Refused as it is, mounted with the rule's options right after
    CFRetain(disk);
    dispatch_async(queue, ^{
        mount_with(disk, name, options);
        CFRelease(disk);
    });
    return DADissenterCreate(kCFAllocatorDefault, kDAReturnNotPermitted, CFSTR("NeoDesk mounts it by the disk rule"));
}

// A mounted volume whose options differ from what the rules want: mounted
// again with them. One NeoDesk mounted with options goes back to a plain
// mount when the rules no longer want them.
void reconcile_options(DADiskRef disk, const std::string &name) {
    if (pending.count(name)) {
        return;
    }
    std::string point;
    const unsigned want = wanted(disk, &point);
    const bool ours_before = remounted.count(name) > 0;
    auto description = DADiskCopyDescription(disk);
    if (!description) {
        return;
    }
    const bool is_mounted = CFDictionaryGetValue(description, kDADiskDescriptionVolumePathKey) != nullptr;
    CFRelease(description);
    if (!is_mounted) {
        return;
    }
    const unsigned now = mounted_with(point);
    // Read-only for another reason (a file system macOS only reads) stays
    unsigned relevant = want | (ours_before ? (ReadOnly | Hidden) : 0);
    if (!volumes.hide_known) {
        relevant &= ~Hidden;
    }
    if ((now & relevant) == (want & relevant) || (!want && !ours_before)) {
        return;
    }
    pending.insert(name);
    // The disk goes along as the context and is released there: the disk the
    // callback gets is Disk Arbitration's own and may be another object
    CFRetain(disk);
    DADiskUnmount(disk, kDADiskUnmountOptionDefault, [](DADiskRef, DADissenterRef error, void *context) {
        auto disk = static_cast<DADiskRef>(context);
        const char *bsd = DADiskGetBSDName(disk);
        note("unmounted", bsd, 0, error);
        if (bsd) {
            pending.erase(bsd);
            if (error) {
                failed.insert(bsd);
            } else {
                mount_with(disk, bsd, wanted(disk));
            }
        }
        CFRelease(disk);
    }, const_cast<void *>(static_cast<const void *>(disk)));
}

void reconciled(DADiskRef disk, DADissenterRef error, void *) {
    const char *name = DADiskGetBSDName(disk);
    if (!name) {
        return;
    }
    pending.erase(name);
    if (error && disks.count(name)) {
        failed.insert(name);
    }
}

void reconcile(DADiskRef disk, const std::string &name) {
    unsigned blocked = restriction(disk);
    if (!blocked) {
        reconcile_options(disk, name);
        return;
    }
    if (pending.count(name)) {
        return;
    }
    auto description = DADiskCopyDescription(disk);
    if (!description) {
        failed.insert(name);
        return;
    }
    const bool mounted = CFDictionaryGetValue(description, kDADiskDescriptionVolumePathKey) != nullptr;
    auto whole = CFDictionaryGetValue(description, kDADiskDescriptionMediaWholeKey);
    const bool eject = (blocked & Optical) && whole && CFEqual(whole, kCFBooleanTrue);
    CFRelease(description);
    if (!mounted && !eject) {
        return;
    }
    pending.insert(name);
    if (mounted) {
        if (eject) {
            DADiskUnmount(disk, kDADiskUnmountOptionWhole, [](DADiskRef disk, DADissenterRef err, void *) {
                if (err || !(restriction(disk) & Optical)) {
                    reconciled(disk, err, nullptr);
                } else {
                    DADiskEject(disk, kDADiskEjectOptionDefault, reconciled, nullptr);
                }
            }, nullptr);
        } else {
            DADiskUnmount(disk, kDADiskUnmountOptionDefault, reconciled, nullptr);
        }
    } else {
        DADiskEject(disk, kDADiskEjectOptionDefault, reconciled, nullptr);
    }
}

void appeared(DADiskRef disk, void *) {
    const char *name = DADiskGetBSDName(disk);
    if (name && !disks.count(name)) {
        CFRetain(disk);
        disks.emplace(name, disk);
        reconcile(disk, name);
    }
}

// Disk Arbitration sends appearance callbacks asynchronously. Enumerate
// current media too so the first report includes already-mounted disks.
bool capture_existing() {
    io_iterator_t media = IO_OBJECT_NULL;
    if (IOServiceGetMatchingServices(MACH_PORT_NULL, IOServiceMatching("IOMedia"), &media) != KERN_SUCCESS) {
        return false;
    }
    while (auto entry = IOIteratorNext(media)) {
        auto disk = DADiskCreateFromIOMedia(kCFAllocatorDefault, session, entry);
        if (disk) {
            appeared(disk, nullptr);
            CFRelease(disk);
        }
        IOObjectRelease(entry);
    }
    IOObjectRelease(media);
    return true;
}

void disappeared(DADiskRef disk, void *) {
    const char *name = DADiskGetBSDName(disk);
    if (!name) {
        return;
    }
    auto found = disks.find(name);
    if (found != disks.end()) {
        CFRelease(found->second);
        disks.erase(found);
    }
    pending.erase(name);
    failed.erase(name);
    ours.erase(name);
    if (remounted.erase(name)) {
        save_remounted();
    }
}

std::string root_whole_disk() {
    std::string name;
    auto root = CFURLCreateWithFileSystemPath(kCFAllocatorDefault, CFSTR("/"), kCFURLPOSIXPathStyle, true);
    auto disk = root ? DADiskCreateFromVolumePath(kCFAllocatorDefault, session, root) : nullptr;
    if (root) {
        CFRelease(root);
    }
    if (disk) {
        name = whole_name(disk);
        CFRelease(disk);
    }
    return name;
}

// Waits up to 15 seconds for the unmounts and mounts NeoDesk started to
// finish, so the report and a short-lived process (--lift-resource-rules,
// which the uninstall runs) see them done.
void settle() {
    for (int i = 0; i < 75; i++) {
        __block bool busy = false;
        dispatch_sync(queue, ^{
            busy = !pending.empty();
        });
        if (!busy) {
            return;
        }
        usleep(200000);
    }
}

// Starts the Disk Arbitration session the rules share. False when it can't.
bool start_session(bool &starting) {
    starting = !session;
    if (!starting) {
        return true;
    }
    session = DASessionCreate(kCFAllocatorDefault);
    if (!session) {
        return false;
    }
    queue = dispatch_queue_create("sk.neode.resource-control", DISPATCH_QUEUE_SERIAL);
    system_whole = root_whole_disk();
    load_remounted();
    DARegisterDiskMountApprovalCallback(session, nullptr, approve_mount, nullptr);
    DARegisterDiskAppearedCallback(session, nullptr, appeared, nullptr);
    DARegisterDiskDisappearedCallback(session, nullptr, disappeared, nullptr);
    DASessionSetDispatchQueue(session, queue);
    return true;
}
} // namespace

// Whether the disk of the root volume is attached by USB: 1 yes, 0 no,
// -1 when Disk Arbitration can't tell. Walks the IOKit parents as
// restriction() does, since an APFS volume's own description may not
// carry the protocol of the disk under its container.
extern "C" int neodesk_macos_system_disk_on_usb() {
    auto da = DASessionCreate(kCFAllocatorDefault);
    if (!da) {
        return -1;
    }
    auto root = CFURLCreateWithFileSystemPath(kCFAllocatorDefault, CFSTR("/"), kCFURLPOSIXPathStyle, true);
    auto disk = root ? DADiskCreateFromVolumePath(kCFAllocatorDefault, da, root) : nullptr;
    if (root) {
        CFRelease(root);
    }
    int found = -1;
    if (disk) {
        found = 0;
        if (auto description = DADiskCopyDescription(disk)) {
            auto protocol = CFDictionaryGetValue(description, kDADiskDescriptionDeviceProtocolKey);
            if (protocol && CFEqual(protocol, CFSTR("USB"))) {
                found = 1;
            }
            CFRelease(description);
        }
        auto media = found ? IO_OBJECT_NULL : DADiskCopyIOMedia(disk);
        while (media) {
            if (IOObjectConformsTo(media, "IOUSBHostDevice") || IOObjectConformsTo(media, "IOUSBDevice")) {
                found = 1;
                IOObjectRelease(media);
                break;
            }
            io_registry_entry_t parent = IO_OBJECT_NULL;
            IORegistryEntryGetParentEntry(media, kIOServicePlane, &parent);
            IOObjectRelease(media);
            media = parent;
        }
        CFRelease(disk);
    }
    CFRelease(da);
    return found;
}

// Called by the Rust controller serially. All Disk Arbitration state
// lives on one dispatch queue, including policy changes and disk callbacks.
extern "C" int neodesk_macos_resource_rules(bool usb, const uint32_t *allowed, size_t count, bool optical) {
    if (geteuid() != 0) {
        return -1;
    }
    if (!session && !usb && !optical) {
        return 0;
    }
    bool starting = false;
    if (!start_session(starting)) {
        return -1;
    }
    __block unsigned incomplete = 0;
    dispatch_sync(queue, ^{
        rules = Rules{usb, optical, {}};
        if (count) {
            rules.allowed.insert(allowed, allowed + count);
        }
        if (starting && !capture_existing()) {
            incomplete = (usb ? Usb : 0) | (optical ? Optical : 0);
        }
        // Report the last observed failures before attempting reconciliation again.
        for (const auto &name : failed) {
            if (auto found = disks.find(name); found != disks.end()) {
                incomplete |= restriction(found->second);
            }
        }
        failed.clear();
        for (const auto &[name, disk] : disks) {
            reconcile(disk, name);
        }
    });
    settle();
    dispatch_sync(queue, ^{
        for (const auto &name : pending) {
            if (auto found = disks.find(name); found != disks.end()) {
                incomplete |= restriction(found->second);
            }
        }
        for (const auto &name : failed) {
            if (auto found = disks.find(name); found != disks.end()) {
                incomplete |= restriction(found->second);
            }
        }
    });
    return incomplete;
}

// The disk rule's read-only disks and hidden partitions: `readonly` (1 on,
// 0 off, -1 as it is) mounts the volumes of removable and external disks
// read-only; with `set_hide`, `hide` (`count` mount points) mounts those
// volumes with nobrowse, which keeps them out of Finder. `images` counts
// disk images as removable disks (the harness). Returns the parts not done
// yet (ReadOnly 4, Hidden 8: a volume busy or being mounted), -1 when Disk
// Arbitration can't start.
extern "C" int neodesk_macos_volume_rules(int readonly, bool images, const char *const *hide, size_t count, bool set_hide) {
    if (geteuid() != 0) {
        return -1;
    }
    bool starting = false;
    if (!session && readonly != 1 && !count) {
        // Nothing wanted and nothing started: volumes NeoDesk mounted with
        // options before a restart still go back
        std::ifstream in(RemountedFile);
        if (!in.good()) {
            return 0;
        }
    }
    if (!start_session(starting)) {
        return -1;
    }
    std::set<std::string> points;
    for (size_t i = 0; i < count; i++) {
        if (hide[i]) {
            points.insert(hide[i]);
        }
    }
    __block unsigned incomplete = 0;
    dispatch_sync(queue, ^{
        if (readonly >= 0) {
            volumes.readonly = readonly == 1;
        }
        volumes.images = images;
        if (set_hide) {
            volumes.hide = points;
            volumes.hide_known = true;
        }
        if (starting && !capture_existing()) {
            incomplete = (volumes.readonly ? ReadOnly : 0) | (volumes.hide.empty() ? 0 : Hidden);
        }
        for (const auto &name : failed) {
            if (auto found = disks.find(name); found != disks.end()) {
                incomplete |= wanted(found->second);
            }
        }
        failed.clear();
        for (const auto &[name, disk] : disks) {
            reconcile(disk, name);
        }
    });
    settle();
    dispatch_sync(queue, ^{
        for (const auto &name : pending) {
            if (auto found = disks.find(name); found != disks.end()) {
                incomplete |= wanted(found->second);
            }
        }
        for (const auto &name : failed) {
            if (auto found = disks.find(name); found != disks.end()) {
                incomplete |= wanted(found->second);
            }
        }
    });
    return incomplete;
}
