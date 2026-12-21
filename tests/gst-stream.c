// Read the portal node with GStreamer and report the same samples as stream.c.
#include <gst/app/gstappsink.h>
#include <gst/video/video.h>
#include <stdio.h>
#include <stdlib.h>

static gboolean sample_frame(GstSample *sample, int width, int height) {
	GstVideoInfo info;
	GstVideoFrame frame;
	if (!gst_video_info_from_caps(&info, gst_sample_get_caps(sample)) ||
	    GST_VIDEO_INFO_FORMAT(&info) != GST_VIDEO_FORMAT_BGRx ||
	    GST_VIDEO_INFO_WIDTH(&info) != width || GST_VIDEO_INFO_HEIGHT(&info) != height ||
	    !gst_video_frame_map(&frame, &info, gst_sample_get_buffer(sample), GST_MAP_READ))
		return FALSE;
	const guint8 *data = GST_VIDEO_FRAME_PLANE_DATA(&frame, 0);
	int stride = GST_VIDEO_FRAME_PLANE_STRIDE(&frame, 0);
	int ys[] = {height / 3, height / 2, 2 * height / 3, height / 2};
	printf("%" G_GINT64_FORMAT, g_get_monotonic_time() / 1000);
	for (int i = 0; i < 4; i++) {
		int x = width / (i == 3 ? 3 : 2);
		const guint8 *pixel = data + (gssize)ys[i] * stride + 4 * x;
		printf(" %02x%02x%02x", pixel[2], pixel[1], pixel[0]);
	}
	puts("");
	fflush(stdout);
	gst_video_frame_unmap(&frame);
	return TRUE;
}

// A corrupt startup buffer can follow the first valid frame. Release it
// before appsink retains it as a preroll sample.
static GstPadProbeReturn check_buffer(GstPad *pad, GstPadProbeInfo *info, gpointer data) {
	(void)pad;
	unsigned *seen = data;
	++*seen;
	GstBuffer *buffer = GST_PAD_PROBE_INFO_BUFFER(info);
	if (!GST_BUFFER_FLAG_IS_SET(buffer, GST_BUFFER_FLAG_CORRUPTED))
		return GST_PAD_PROBE_OK;
	if (*seen > 2)
		exit(2);
	fprintf(stderr, "Discarded corrupt startup buffer\n");
	return GST_PAD_PROBE_DROP;
}

int main(int argc, char **argv) {
	if (argc != 5)
		return 1;
	gst_init(NULL, NULL);
	int width = atoi(argv[3]), height = atoi(argv[4]);
	GstElement *pipeline = gst_pipeline_new(NULL);
	GstElement *source = gst_element_factory_make("pipewiresrc", NULL);
	GstElement *sink = gst_element_factory_make("appsink", NULL);
	if (!pipeline || !source || !sink) {
		fprintf(stderr, "Missing pipeline, pipewiresrc or appsink\n");
		return 2;
	}
	// Portal PTS values use the monotonic clock epoch, including after relogin.
	GstClock *clock = gst_system_clock_obtain();
	gst_pipeline_use_clock(GST_PIPELINE(pipeline), clock);
	gst_object_unref(clock);
	gst_element_set_start_time(pipeline, GST_CLOCK_TIME_NONE);
	gst_element_set_base_time(pipeline, 0);
	// The portal returns a node ID, not a PipeWire object serial.
	g_object_set(source, "fd", atoi(argv[1]), "path", argv[2], "provide-clock", FALSE, NULL);
	unsigned seen = 0;
	GstPad *pad = gst_element_get_static_pad(source, "src");
	gst_pad_add_probe(pad, GST_PAD_PROBE_TYPE_BUFFER, check_buffer, &seen, NULL);
	gst_object_unref(pad);
	g_object_set(sink, "enable-last-sample", FALSE, "sync", FALSE, "async", FALSE, NULL);
	gst_bin_add_many(GST_BIN(pipeline), source, sink, NULL);
	GstCaps *caps = gst_caps_new_simple("video/x-raw", "format", G_TYPE_STRING, "BGRx",
	    "width", G_TYPE_INT, width, "height", G_TYPE_INT, height, NULL);
	gboolean linked = gst_element_link_filtered(source, sink, caps);
	gst_caps_unref(caps);
	if (!linked || gst_element_set_state(pipeline, GST_STATE_PLAYING) == GST_STATE_CHANGE_FAILURE) {
		fprintf(stderr, "GStreamer pipeline failed to %s\n", linked ? "start" : "link");
		return 2;
	}
	gint64 start = 0;
	unsigned count = 0;
	int result = 1;
	for (;;) {
		GstSample *sample = gst_app_sink_try_pull_sample(GST_APP_SINK(sink), 3 * GST_SECOND);
		if (!sample) {
			fprintf(stderr, "GStreamer stopped after %u frames\n", count);
			break;
		}
		gboolean valid = sample_frame(sample, width, height);
		gst_sample_unref(sample);
		if (!valid)
			break;
		gint64 now = g_get_monotonic_time();
		if (++count == 2)
			start = now;
		if (start && now - start >= 6 * G_USEC_PER_SEC) {
			result = 0;
			break;
		}
	}
	gst_element_set_state(pipeline, GST_STATE_NULL);
	gst_object_unref(pipeline);
	return result;
}
