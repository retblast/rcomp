// Consume the portal's restricted remote. Return only the four RGB probes.
#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>
#include <stdio.h>
#include <stdlib.h>

struct capture {
	struct pw_main_loop *loop;
	struct pw_stream *stream;
	uint32_t width, height, frames;
};

static void process(void *data) {
	struct capture *c = data;
	struct pw_buffer *buffer = pw_stream_dequeue_buffer(c->stream);
	if (!buffer)
		return;
	struct spa_data *plane = &buffer->buffer->datas[0];
	struct spa_chunk *chunk = plane->chunk;
	if (chunk->size && !(chunk->flags & (SPA_CHUNK_FLAG_CORRUPTED | SPA_CHUNK_FLAG_EMPTY))) {
		if (!plane->data || chunk->stride < (int)c->width * 4 ||
		    chunk->offset > plane->maxsize || chunk->size > plane->maxsize - chunk->offset ||
		    (uint64_t)chunk->stride * c->height > chunk->size)
			exit(2);
		uint32_t ys[] = {c->height / 3, c->height / 2, 2 * c->height / 3, c->height / 2};
		for (unsigned i = 0; i < 4; i++) {
			uint32_t x = c->width / (i == 3 ? 3 : 2);
			uint8_t *p = (uint8_t *)plane->data + chunk->offset + ys[i] * chunk->stride + 4 * x;
			printf("%02x%02x%02x ", p[2], p[1], p[0]);
		}
		puts("");
		fflush(stdout);
		if (++c->frames == 5)
			pw_main_loop_quit(c->loop);
	}
	pw_stream_queue_buffer(c->stream, buffer);
}

static const struct pw_stream_events events = {
	.version = PW_VERSION_STREAM_EVENTS,
	.process = process,
};

int main(int argc, char **argv) {
	if (argc != 5)
		return 1;
	pw_init(NULL, NULL);
	struct capture c = {.width = atoi(argv[3]), .height = atoi(argv[4])};
	c.loop = pw_main_loop_new(NULL);
	if (!c.loop)
		return 2;
	struct pw_context *context = pw_context_new(pw_main_loop_get_loop(c.loop), NULL, 0);
	if (!context)
		return 2;
	struct pw_core *core = pw_context_connect_fd(context, atoi(argv[1]), NULL, 0);
	if (!core)
		return 2;
	c.stream = pw_stream_new(core, "monitor probe", NULL);
	if (!c.stream)
		return 2;
	struct spa_hook listener = {0};
	pw_stream_add_listener(c.stream, &listener, &events, &c);
	uint8_t buffer[1024];
	struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(buffer, sizeof(buffer));
	struct spa_video_info_raw info = {
		.format = SPA_VIDEO_FORMAT_BGRx,
		.size = {c.width, c.height},
	};
	const struct spa_pod *format = spa_format_video_raw_build(&builder, SPA_PARAM_EnumFormat, &info);
	if (pw_stream_connect(c.stream, PW_DIRECTION_INPUT, atoi(argv[2]),
	                      PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS, &format, 1) < 0)
		return 2;
	pw_main_loop_run(c.loop);
	pw_stream_destroy(c.stream);
	pw_core_disconnect(core);
	pw_context_destroy(context);
	pw_main_loop_destroy(c.loop);
	pw_deinit();
	return c.frames == 5 ? 0 : 1;
}
