// Guest-only three-contact touchpad for the KMS integration test.
#include <fcntl.h>
#include <linux/uinput.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

static int pad;

static void check(int result) {
	if (result < 0) {
		perror("virtual touchpad");
		exit(1);
	}
}

static void axis(int code, int max, int resolution) {
	struct uinput_abs_setup setup = {
		.code = code, .absinfo = {.maximum = max, .resolution = resolution}
	};
	check(ioctl(pad, UI_SET_ABSBIT, code));
	check(ioctl(pad, UI_ABS_SETUP, &setup));
}

static void emit(int type, int code, int value) {
	struct input_event event = {.type = type, .code = code, .value = value};
	if (write(pad, &event, sizeof(event)) != sizeof(event))
		exit(1);
}

int main(int argc, char **argv) {
	if (argc != 2 || access("/run/rcomp-0", F_OK))
		return 1;
	int rollback = argv[1][0] == 's';
	int direction = argv[1][0] == 'r' ? 1 : -1;
	pad = open("/dev/uinput", O_WRONLY);
	check(pad);
	check(ioctl(pad, UI_SET_EVBIT, EV_KEY));
	check(ioctl(pad, UI_SET_EVBIT, EV_ABS));
	check(ioctl(pad, UI_SET_PROPBIT, INPUT_PROP_POINTER));
	check(ioctl(pad, UI_SET_PROPBIT, INPUT_PROP_BUTTONPAD));
	int keys[] = {BTN_LEFT, BTN_TOUCH, BTN_TOOL_FINGER, BTN_TOOL_DOUBLETAP, BTN_TOOL_TRIPLETAP};
	for (size_t i = 0; i < sizeof(keys)/sizeof(keys[0]); i++)
		check(ioctl(pad, UI_SET_KEYBIT, keys[i]));
	axis(ABS_X, 1200, 10);
	axis(ABS_Y, 700, 10);
	axis(ABS_MT_POSITION_X, 1200, 10);
	axis(ABS_MT_POSITION_Y, 700, 10);
	axis(ABS_MT_SLOT, 4, 0);
	axis(ABS_MT_TRACKING_ID, 65535, 0);
	struct uinput_setup setup = {.name = "Virtual touchpad", .id.bustype = BUS_USB};
	check(ioctl(pad, UI_DEV_SETUP, &setup));
	check(ioctl(pad, UI_DEV_CREATE));
	usleep(700000);
	for (int frame = 0; frame <= (rollback ? 6 : 12); frame++) {
		int x = 600 + direction * (frame * 16 - 320);
		emit(EV_KEY, BTN_TOUCH, 1);
		emit(EV_KEY, BTN_TOOL_TRIPLETAP, 1);
		for (int i = 0; i < 3; i++) {
			emit(EV_ABS, ABS_MT_SLOT, i);
			if (!frame)
				emit(EV_ABS, ABS_MT_TRACKING_ID, i + 1);
			emit(EV_ABS, ABS_MT_POSITION_X, x + (i-1)*100);
			emit(EV_ABS, ABS_MT_POSITION_Y, 300 + i*30);
		}
		emit(EV_ABS, ABS_X, x - 100);
		emit(EV_ABS, ABS_Y, 300);
		emit(EV_SYN, SYN_REPORT, 0);
		if (frame == (direction < 0 ? 6 : 12)) {
			usleep(350000);
			puts(rollback ? "HOLD_SHORT" : direction < 0 ? "HOLD_LEFT" : "HOLD_RIGHT");
			fflush(stdout);
			usleep(direction < 0 ? 600000 : 1400000);
		}
		usleep(8000);
	}
	emit(EV_KEY, BTN_TOUCH, 0);
	emit(EV_KEY, BTN_TOOL_TRIPLETAP, 0);
	for (int i = 0; i < 3; i++) {
		emit(EV_ABS, ABS_MT_SLOT, i);
		emit(EV_ABS, ABS_MT_TRACKING_ID, -1);
	}
	emit(EV_SYN, SYN_REPORT, 0);
	fprintf(stderr, "RELEASE_%s\n", rollback ? "SHORT" : direction < 0 ? "LEFT" : "RIGHT");
	usleep(400000);
	check(ioctl(pad, UI_DEV_DESTROY));
	return 0;
}
