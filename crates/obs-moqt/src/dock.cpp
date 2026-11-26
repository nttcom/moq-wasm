// The MoQT dock: edits the `moqt_service` settings and makes that service
// OBS's stream destination. OBS's own Settings -> Stream page lists only its
// built-in services, so the dock is where a user enters these settings. With
// the `htj2k` feature (`OBS_MOQT_HTJ2K`), it also starts and stops
// `moqt_htj2k_output` with the same settings and a namespace of its own.
//
// The class has no signals or slots of its own, so the file needs no moc.

// Qt 6.8 calls `__yield()` on Arm without declaring it, which recent clang
// rejects; this header declares it.
#if defined(__aarch64__) && __has_include(<arm_acle.h>)
#include <arm_acle.h>
#endif

#include <QtCore/QMetaObject>
#include <QtWidgets/QCheckBox>
#include <QtWidgets/QFormLayout>
#include <QtWidgets/QLabel>
#include <QtWidgets/QLineEdit>
#include <QtWidgets/QPushButton>
#include <QtWidgets/QWidget>

// The part of libobs and obs-frontend-api this file uses, declared by hand
// from the OBS Studio 32.0 headers (`obs.h`, `obs-data.h`,
// `obs-frontend-api.h`, `callback/signal.h`) so that the build needs no OBS
// sources.
extern "C" {
struct obs_data;
struct obs_service;
struct obs_output;
struct signal_handler;
struct calldata;

obs_data *obs_data_create();
void obs_data_release(obs_data *data);
void obs_data_set_string(obs_data *data, const char *name, const char *value);
void obs_data_set_bool(obs_data *data, const char *name, bool value);
const char *obs_data_get_string(obs_data *data, const char *name);
bool obs_data_get_bool(obs_data *data, const char *name);

obs_service *obs_service_create(const char *id, const char *name, obs_data *settings, obs_data *hotkey_data);
void obs_service_release(obs_service *service);
const char *obs_service_get_id(const obs_service *service);
// Returns a new reference.
obs_data *obs_service_get_settings(const obs_service *service);

bool obs_frontend_add_dock_by_id(const char *id, const char *title, void *widget);
void obs_frontend_add_event_callback(void (*callback)(int event, void *data), void *data);
void obs_frontend_remove_event_callback(void (*callback)(int event, void *data), void *data);
// Returns a borrowed reference.
obs_service *obs_frontend_get_streaming_service();
void obs_frontend_set_streaming_service(obs_service *service);
void obs_frontend_save_streaming_service();
bool obs_frontend_streaming_active();

obs_output *obs_output_create(const char *id, const char *name, obs_data *settings, obs_data *hotkey_data);
void obs_output_release(obs_output *output);
void obs_output_update(obs_output *output, obs_data *settings);
bool obs_output_start(obs_output *output);
void obs_output_stop(obs_output *output);
bool obs_output_active(const obs_output *output);
const char *obs_output_get_last_error(obs_output *output);
signal_handler *obs_output_get_signal_handler(const obs_output *output);
void signal_handler_connect(signal_handler *handler, const char *signal, void (*callback)(void *data, calldata *cd),
			    void *data);
void signal_handler_disconnect(signal_handler *handler, const char *signal,
			       void (*callback)(void *data, calldata *cd), void *data);
}

namespace {

// `enum obs_frontend_event`.
constexpr int OBS_FRONTEND_EVENT_PROFILE_CHANGED = 15;
constexpr int OBS_FRONTEND_EVENT_EXIT = 17;
constexpr int OBS_FRONTEND_EVENT_FINISHED_LOADING = 26;

constexpr const char *SERVICE_ID = "moqt_service";
constexpr const char *HTJ2K_OUTPUT_ID = "moqt_htj2k_output";

class MoqtDock : public QWidget {
public:
	MoqtDock()
	{
		token->setEchoMode(QLineEdit::Password);
		server->setPlaceholderText("moqt://relay.example.com:443");
		name_space->setPlaceholderText("obs/live");
		token_file->setPlaceholderText("Instead of a token");

		auto *layout = new QFormLayout(this);
		layout->addRow("Relay URL", server);
		layout->addRow("Namespace", name_space);
		layout->addRow("Token", token);
		layout->addRow("Token file", token_file);
		layout->addRow(skip_tls_verify);
		layout->addRow(use);
		layout->addRow(status);
#ifdef OBS_MOQT_HTJ2K
		htj2k_namespace->setPlaceholderText("cameras/obs");
		layout->addRow("HTJ2K namespace", htj2k_namespace);
		layout->addRow(htj2k_toggle);
		layout->addRow(htj2k_status);
		connect(htj2k_toggle, &QPushButton::clicked, this, [this] { toggle_htj2k(); });
#endif

		connect(use, &QPushButton::clicked, this, [this] { use_for_streaming(); });
		obs_frontend_add_event_callback(on_frontend_event, this);
	}

	~MoqtDock() override
	{
		obs_frontend_remove_event_callback(on_frontend_event, this);
		release_htj2k();
	}

private:
	QLineEdit *server = new QLineEdit;
	QLineEdit *name_space = new QLineEdit;
	QLineEdit *token = new QLineEdit;
	QLineEdit *token_file = new QLineEdit;
	QCheckBox *skip_tls_verify = new QCheckBox("Skip TLS verification");
	QPushButton *use = new QPushButton("Use for streaming");
	QLabel *status = new QLabel;
	QLineEdit *htj2k_namespace = new QLineEdit;
	QPushButton *htj2k_toggle = new QPushButton("Start HTJ2K");
	QLabel *htj2k_status = new QLabel;
	// Created on the first start and kept, so OBS's frame count and the last
	// error stay readable between runs.
	obs_output *htj2k = nullptr;

	static void on_frontend_event(int event, void *data)
	{
		auto *dock = static_cast<MoqtDock *>(data);
		if (event == OBS_FRONTEND_EVENT_FINISHED_LOADING || event == OBS_FRONTEND_EVENT_PROFILE_CHANGED)
			dock->load();
		// The output must go before libobs shuts down, which is before Qt
		// destroys the dock.
		if (event == OBS_FRONTEND_EVENT_EXIT)
			dock->release_htj2k();
	}

	// Shows whether the profile's stream destination is MoQT and, when it
	// is, its settings.
	void load()
	{
		obs_service *service = obs_frontend_get_streaming_service();
		bool is_moqt = service && qstrcmp(obs_service_get_id(service), SERVICE_ID) == 0;
		status->setText(is_moqt ? "MoQT is the stream destination" : "MoQT is not the stream destination");
		if (!is_moqt)
			return;
		obs_data *settings = obs_service_get_settings(service);
		server->setText(obs_data_get_string(settings, "server"));
		name_space->setText(obs_data_get_string(settings, "namespace"));
		token->setText(obs_data_get_string(settings, "bearer_token"));
		token_file->setText(obs_data_get_string(settings, "bearer_token_file"));
		skip_tls_verify->setChecked(obs_data_get_bool(settings, "insecure_skip_tls_verify"));
		obs_data_release(settings);
	}

	// A pasted value often carries line breaks, and none of these values holds
	// whitespace.
	static QByteArray without_whitespace(const QLineEdit *field)
	{
		return field->text().simplified().remove(' ').toUtf8();
	}

	// The five settings `moqt_output` and `moqt_htj2k_output` read, with
	// `namespace` taken from `namespace_field`, or null after showing in
	// `label` what the output would refuse.
	obs_data *settings_with(const QLineEdit *namespace_field, QLabel *label)
	{
		const QByteArray server_value = without_whitespace(server);
		const QByteArray namespace_value = without_whitespace(namespace_field);
		const QByteArray token_value = without_whitespace(token);
		const QByteArray token_file_value = token_file->text().trimmed().toUtf8();
		const char *missing = server_value.isEmpty() ? "Enter the relay URL"
				      : namespace_value.isEmpty() ? "Enter the namespace"
				      : token_value.isEmpty() == token_file_value.isEmpty()
						? "Enter either a token or a token file"
						: nullptr;
		if (missing) {
			label->setText(missing);
			return nullptr;
		}
		obs_data *settings = obs_data_create();
		obs_data_set_string(settings, "server", server_value.constData());
		obs_data_set_string(settings, "namespace", namespace_value.constData());
		obs_data_set_string(settings, "bearer_token", token_value.constData());
		obs_data_set_string(settings, "bearer_token_file", token_file_value.constData());
		obs_data_set_bool(settings, "insecure_skip_tls_verify", skip_tls_verify->isChecked());
		return settings;
	}

	// OBS keeps the service of a running stream, so the destination changes
	// only between streams.
	void use_for_streaming()
	{
		if (obs_frontend_streaming_active()) {
			status->setText("Stop streaming to change the destination");
			return;
		}
		obs_data *settings = settings_with(name_space, status);
		if (!settings)
			return;
		obs_service *service = obs_service_create(SERVICE_ID, "default_service", settings, nullptr);
		obs_data_release(settings);
		obs_frontend_set_streaming_service(service);
		obs_frontend_save_streaming_service();
		obs_service_release(service);
		load();
	}

	// Stops a running HTJ2K output, or starts it with the dock's settings.
	// The output connects after `obs_output_start` returns, so the outcome
	// arrives as its `start` or `stop` signal.
	void toggle_htj2k()
	{
		if (htj2k && obs_output_active(htj2k)) {
			obs_output_stop(htj2k);
			return;
		}
		obs_data *settings = settings_with(htj2k_namespace, htj2k_status);
		if (!settings)
			return;
		if (!htj2k) {
			htj2k = obs_output_create(HTJ2K_OUTPUT_ID, "MoQT HTJ2K", settings, nullptr);
			signal_handler *handler = obs_output_get_signal_handler(htj2k);
			signal_handler_connect(handler, "start", on_htj2k_started, this);
			signal_handler_connect(handler, "stop", on_htj2k_stopped, this);
		} else {
			obs_output_update(htj2k, settings);
		}
		obs_data_release(settings);
		if (!obs_output_start(htj2k)) {
			show_htj2k_stopped();
			return;
		}
		htj2k_toggle->setText("Stop HTJ2K");
		htj2k_status->setText("Connecting");
	}

	// libobs signals on its own threads, and Qt widgets belong to the UI
	// thread.
	static void on_htj2k_started(void *data, calldata *)
	{
		auto *dock = static_cast<MoqtDock *>(data);
		QMetaObject::invokeMethod(dock, [dock] { dock->htj2k_status->setText("Publishing"); },
					  Qt::QueuedConnection);
	}

	static void on_htj2k_stopped(void *data, calldata *)
	{
		auto *dock = static_cast<MoqtDock *>(data);
		QMetaObject::invokeMethod(dock, [dock] { dock->show_htj2k_stopped(); }, Qt::QueuedConnection);
	}

	void show_htj2k_stopped()
	{
		htj2k_toggle->setText("Start HTJ2K");
		const char *error = htj2k ? obs_output_get_last_error(htj2k) : nullptr;
		htj2k_status->setText(error && *error ? error : "Stopped");
	}

	void release_htj2k()
	{
		if (!htj2k)
			return;
		signal_handler *handler = obs_output_get_signal_handler(htj2k);
		signal_handler_disconnect(handler, "start", on_htj2k_started, this);
		signal_handler_disconnect(handler, "stop", on_htj2k_stopped, this);
		obs_output_stop(htj2k);
		obs_output_release(htj2k);
		htj2k = nullptr;
	}
};

} // namespace

// Called once from `obs_module_load`, on OBS's UI thread. OBS owns the widget.
extern "C" void obs_moqt_add_dock()
{
	obs_frontend_add_dock_by_id("obs-moqt-dock", "MoQT", new MoqtDock);
}
