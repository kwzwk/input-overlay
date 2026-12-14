//raw soup hwHid for boards soup's AnalogueKeyboard doesnt know (royuan.rs)
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <exception>
#include <vector>

#include <soup/hwHid.hpp>

struct io_hid_list
{
	std::vector<soup::hwHid> devices;
};

struct io_hid_info
{
	uint16_t vendor_id;
	uint16_t product_id;
	uint16_t usage_page;
	uint16_t usage;
	uint16_t input_report_byte_length;
	uint16_t feature_report_byte_length;
	int have_permission;
};

using io_hid = soup::hwHid;

extern "C"
{
	io_hid_list* io_hid_list_all()
	{
		try
		{
			return new io_hid_list{soup::hwHid::getAll()};
		}
		catch (const std::exception&)
		{
			return nullptr;
		}
	}

	size_t io_hid_list_len(const io_hid_list* list)
	{
		return list ? list->devices.size() : 0;
	}

	io_hid_info io_hid_list_info(const io_hid_list* list, size_t index)
	{
		const auto& hid = list->devices[index];

		return {
			hid.vendor_id,
			hid.product_id,
			hid.usage_page,
			hid.usage,
			hid.input_report_byte_length,
			hid.feature_report_byte_length,
			hid.havePermission() ? 1 : 0,
		};
	}

	//two nodes of one board, same serial
	int io_hid_list_same_device(const io_hid_list* list, size_t a, size_t b)
	{
		try
		{
			return list->devices[a].isSamePhysicalDeviceAs(list->devices[b]) ? 1 : 0;
		}
		catch (const std::exception&)
		{
			return 0;
		}
	}

	//moves a node out of the list... freed with io_hid_free
	io_hid* io_hid_list_take(io_hid_list* list, size_t index)
	{
		if (!list || index >= list->devices.size() || !list->devices[index].isValid())
			return nullptr;

		return new soup::hwHid(std::move(list->devices[index]));
	}

	void io_hid_list_free(io_hid_list* list)
	{
		delete list;
	}

	//data starts with the report id
	int io_hid_send_feature(const io_hid* hid, const uint8_t* data, size_t len)
	{
		try
		{
			soup::Buffer<> buf;
			buf.append(data, len);

			return hid->sendFeatureReport(std::move(buf)) ? 1 : 0;
		}
		catch (const std::exception&)
		{
			return 0;
		}
	}

	//the reply, report id first.. 0 on failure
	size_t io_hid_get_feature(const io_hid* hid, uint8_t* out, size_t capacity)
	{
		try
		{
			soup::Buffer<> buf;
			buf.push_back(0);
			hid->receiveFeatureReport(buf);

			const size_t len = buf.size() < capacity ? buf.size() : capacity;
			std::memcpy(out, buf.data(), len);

			return len;
		}
		catch (const std::exception&)
		{
			return 0;
		}
	}

	//blocks for one input report, report id first.. 0 when cancelled or gone
	size_t io_hid_receive(io_hid* hid, uint8_t* out, size_t capacity)
	{
		try
		{
			const auto& buf = hid->receiveReportWithReportId();
			const size_t len = buf.size() < capacity ? buf.size() : capacity;
			std::memcpy(out, buf.data(), len);

			return len;
		}
		catch (const std::exception&)
		{
			return 0;
		}
	}

	//wakes up a blocked io_hid_receive from another thread
	void io_hid_cancel(io_hid* hid)
	{
		hid->cancelReceiveReport();
	}

	void io_hid_free(io_hid* hid)
	{
		delete hid;
	}
}
